//! Tests for execution-time limits and garbage collection.
//!
//! Allocator-backed memory limits are exercised through worker subprocesses.

#[cfg(not(any(unix, windows)))]
use std::time::Instant as ThreadTime;
use std::{
    borrow::Cow,
    fmt::Write,
    hint::spin_loop,
    thread,
    time::{Duration, Instant},
};

#[cfg(any(unix, windows))]
use cpu_time::ThreadTime;
use insta::{allow_duplicates, assert_snapshot};
use monty::{MontyRepl, MontyRun, RunProgress};
use monty_types::{
    CompileOptions, ExcType, MontyException, MontyObject, NameLookupResult, PrintWriter, PrintWriterCallback,
    ResourceLimits, ResourceTracker,
};

/// Terminal errors must cross each native caller before unwinding its Python frame.
#[test]
fn terminal_error_respects_synchronous_reentry_boundaries() {
    let code = "\
def fail():
    return ''.ljust(width, 'é')

def middle():
    for value in iter(fail, None):
        pass

def outer():
    for value in iter(middle, None):
        pass

outer()
";
    let mut runner = MontyRun::new(
        code.to_owned(),
        "test.py",
        vec!["width".to_owned()],
        CompileOptions::default(),
    )
    .unwrap();
    // Twice this width exceeds StringBuilder's capacity ceiling without attempting an allocation.
    let width = isize::MAX as usize / 2 + 1;
    let error = runner
        .run_no_limits(vec![MontyObject::int(i64::try_from(width).unwrap())])
        .expect_err("oversized padding must return a terminal MemoryError");
    assert_eq!(error.exc_type(), ExcType::MemoryError);
    let message = error
        .message()
        .unwrap()
        .replace(&(width * 2).to_string(), "<requested>")
        .replace(&isize::MAX.to_string(), "<limit>");
    insta::assert_snapshot!(message, @"memory limit exceeded: <requested> bytes > <limit> bytes");
    let frames: Vec<_> = error
        .traceback()
        .iter()
        .map(|frame| (frame.frame_name.as_deref(), frame.start.line))
        .collect();
    assert_eq!(
        frames,
        vec![
            (Some("<module>"), 12),
            (Some("outer"), 9),
            (Some("middle"), 5),
            (Some("fail"), 2)
        ]
    );
}

/// Resolves consecutive `NameLookup` yields by providing a `Function` object for each name.
///
/// External functions are no longer declared upfront. Instead, the VM yields `NameLookup`
/// when it encounters an unresolved name. This helper resolves all such lookups until
/// a different progress variant is reached.
fn resolve_name_lookups(mut progress: RunProgress) -> Result<RunProgress, MontyException> {
    while let RunProgress::NameLookup(lookup) = progress {
        let name = lookup.name.clone();
        progress = lookup.resume(
            NameLookupResult::Value(MontyObject::function(name, None)),
            PrintWriter::Stdout,
        )?;
    }
    Ok(progress)
}

/// Test that GC properly collects dict cycles.
///
/// Each iteration creates a fresh `d1 <-> d2` cycle and the next iteration's
/// reassignment leaves it unreachable. Trial deletion enrolls those entries
/// as cycle-root candidates via `dec_ref`; the alloc-count interval is what
/// actually fires the collector at a controlled rate.
#[test]
#[cfg(feature = "ref-count-return")]
fn gc_collects_dict_cycles_via_has_refs() {
    // Create 200,001 dict cycles. Each iteration allocates two GC-tracked
    // dicts and forms a cycle between them; on the next iteration, both are
    // reassigned and the cycle is unreachable.
    //
    // GC fires every DEFAULT_GC_INTERVAL (100,000) GC-tracked allocations
    // when there are pending cycle candidates. With ~400k allocations across
    // 200,001 iterations, the collector must run at least once.
    let code = r"
# Create many dict cycles
for i in range(200001):
    d1 = {}
    d2 = {'ref': d1}
    d1['ref'] = d2    # Cycle formed; reassignment next iteration seeds the GC

# Create final result (not a cycle)
result = 'done'
result
";
    let mut ex = MontyRun::new(code.to_owned(), "test.py", vec![], CompileOptions::default()).unwrap();

    let output = ex.run_ref_counts(vec![]).expect("should succeed");

    // DEFAULT_GC_INTERVAL is 100,000. With 200,001 iterations creating dict
    // cycles, GC must have run at least once, resetting allocations_since_gc.
    // If the collector never ran, allocations_since_gc would be ~400k
    // (2 dicts per iteration).
    assert!(
        output.allocations_since_gc < 100_000,
        "GC should have run: allocations_since_gc = {}",
        output.allocations_since_gc
    );

    // Verify that GC collected most cycles.
    // If GC failed to collect cycles, heap_count would be >> 400k.
    // We allow a small number of extra objects for implementation details.
    assert!(
        output.heap_count < 20,
        "GC should collect most unreachable dict cycles: {} heap objects (expected < 20)",
        output.heap_count
    );
}

/// Test that GC collects cycles between lists and their iterators.
#[test]
#[cfg(feature = "ref-count-return")]
fn gc_collects_list_iterator_cycles() {
    let code = r"
for i in range(100001):
    a = []
    iterator = iter(a)
    a.append(iterator)

result = [1, 2, 3]
len(result)
";
    let mut ex = MontyRun::new(code.to_owned(), "test.py", vec![], CompileOptions::default()).unwrap();

    let output = ex.run_ref_counts(vec![]).expect("should succeed");

    assert!(
        output.heap_count < 30,
        "GC should collect list-iterator cycles: {} heap objects (expected < 30)",
        output.heap_count
    );
}

/// Test that GC traces sources retained by tuple and dictionary iterators.
#[test]
#[cfg(feature = "ref-count-return")]
fn gc_collects_concrete_iterator_cycles() {
    let code = r"
for i in range(100001):
    container = []
    source = (container,)
    iterator = iter(source)
    container.append(iterator)

    mapping = {}
    iterator = iter(mapping)
    mapping['iterator'] = iterator

result = [1, 2, 3]
len(result)
";
    let mut ex = MontyRun::new(code.to_owned(), "test.py", vec![], CompileOptions::default()).unwrap();

    let output = ex.run_ref_counts(vec![]).expect("should succeed");

    assert!(
        output.heap_count < 40,
        "GC should collect concrete iterator cycles: {} heap objects (expected < 40)",
        output.heap_count
    );
}

/// Cycles through `callable_iterator` / `list_iterator` must be collected even
/// when the iterator is the last external reference dropped.
#[test]
#[cfg(feature = "ref-count-return")]
fn gc_collects_iterator_cycles_rooted_by_the_iterator() {
    let code = r"
class Src:
    def step(self):
        return 1

roots = []
for i in range(2000):
    o = Src()
    it = iter(o.step, 0)
    o.it = it
    roots.append(it)

    a = []
    li = iter(a)
    a.append(li)
    roots.append(li)

roots = None

for i in range(2000):
    d = {}
    d['self'] = d

result = 'done'
result
";
    let mut ex = MontyRun::new(code.to_owned(), "test.py", vec![], CompileOptions::default()).unwrap();

    let tracker = ResourceTracker::new(ResourceLimits::default().gc_interval(500));
    let output = ex.run_ref_counts_with_tracker(vec![], tracker).expect("should succeed");

    assert!(
        output.heap_count < 20,
        "GC should collect iterator-rooted cycles: {} heap objects (expected < 20)",
        output.heap_count
    );
}

/// Collecting a map must release earlier heap results when a later callback raises.
#[test]
#[cfg(feature = "ref-count-return")]
fn map_callback_error_drops_prior_heap_results() {
    let code = r"
def build(value):
    if value == 2:
        raise ValueError('stop')
    return [value]

try:
    list(map(build, [1, 2]))
    assert False, 'expected callback error'
except ValueError as exc:
    assert str(exc) == 'stop'

result = 'done'
result
";
    let mut run = MontyRun::new(code.to_owned(), "test.py", vec![], CompileOptions::default()).expect("should parse");
    let output = run.run_ref_counts(vec![]).expect("should run");

    assert_eq!(output.unreachable, Vec::<String>::new());
}

/// A two-source map owns the first argument while advancing the
/// second iterator. If that iterator raises, the first value must be dropped.
#[test]
#[cfg(feature = "ref-count-return")]
fn map_second_iterator_error_drops_current_argument() {
    let code = r"
class RaisingIterator:
    def __iter__(self):
        return self

    def __next__(self):
        raise ValueError('stop')

def combine(a, b):
    return (a, b)

try:
    next(map(combine, [[1]], RaisingIterator()))
    assert False, 'expected second iterator to raise'
except ValueError as exc:
    assert str(exc) == 'stop'

result = 'done'
result
";
    let mut run = MontyRun::new(code.to_owned(), "test.py", vec![], CompileOptions::default()).expect("should parse");
    let output = run.run_ref_counts(vec![]).expect("should run");

    assert_eq!(output.unreachable, Vec::<String>::new());
}

/// A later iterator error must release all arguments already collected for the callback.
#[test]
#[cfg(feature = "ref-count-return")]
fn map_later_iterator_error_drops_current_arguments() {
    let code = r"
class RaisingIterator:
    def __iter__(self):
        return self

    def __next__(self):
        raise ValueError('stop')

def combine(a, b, c):
    return (a, b, c)

try:
    next(map(combine, [[1]], [[2]], RaisingIterator()))
    assert False, 'expected third iterator to raise'
except ValueError as exc:
    assert str(exc) == 'stop'

result = 'done'
result
";
    let mut run = MontyRun::new(code.to_owned(), "test.py", vec![], CompileOptions::default()).expect("should parse");
    let output = run.run_ref_counts(vec![]).expect("should run");

    assert_eq!(output.unreachable, Vec::<String>::new());
}

/// The generic multi-iterable path must also drop arguments already collected
/// for a call when a later iterator is exhausted normally.
#[test]
#[cfg(feature = "ref-count-return")]
fn map_later_iterator_exhaustion_drops_current_arguments() {
    let code = r"
def combine(a, b, c):
    return a[0] + b[0] + c[0]

result = list(map(combine, [[1], [4]], [[2], [5]], [[3]]))
result
";
    let mut run = MontyRun::new(code.to_owned(), "test.py", vec![], CompileOptions::default()).expect("should parse");
    let output = run.run_ref_counts(vec![]).expect("should run");

    assert_eq!(output.value, MontyObject::list([MontyObject::int(6)]));
    assert_eq!(output.unreachable, Vec::<String>::new());
}

/// Test that GC properly collects self-referencing list cycles.
///
/// Each iteration's `a.append(a)` produces a self-referencing list; the next
/// iteration's reassignment leaves the previous list unreachable. Trial
/// deletion enrolls it as a candidate via `dec_ref`, and the alloc-count
/// interval triggers the collector once enough have accumulated.
#[test]
#[cfg(feature = "ref-count-return")]
fn gc_collects_list_cycles() {
    // Create 200,001 self-referencing list cycles. Each iteration:
    // - Creates empty list `a`
    // - Appends `a` to itself (creating a self-reference cycle)
    // - On next iteration, `a` is reassigned, making the cycle unreachable
    //
    // GC fires every DEFAULT_GC_INTERVAL (100,000) GC-tracked allocations
    // when there are pending candidates. With 200,001 iterations the
    // collector must run at least twice. After it runs, only the final
    // cycle should remain.
    let code = r"
# Create many self-referencing list cycles
for i in range(200001):
    a = []
    a.append(a)  # Creates cycle; reassignment next iteration seeds the GC

# Create final result (not a cycle)
result = [1, 2, 3]
len(result)
";
    let mut ex = MontyRun::new(code.to_owned(), "test.py", vec![], CompileOptions::default()).unwrap();

    let output = ex.run_ref_counts(vec![]).expect("should succeed");

    // DEFAULT_GC_INTERVAL is 100,000. With 200,001 iterations creating list
    // cycles, GC must have run at least twice, resetting allocations_since_gc.
    assert!(
        output.allocations_since_gc < 100_000,
        "GC should have run: allocations_since_gc = {}",
        output.allocations_since_gc
    );

    // Verify that GC collected most cycles.
    // If GC failed to collect cycles, heap_count would be >> 200k.
    assert!(
        output.heap_count < 20,
        "GC should collect most unreachable list cycles: {} heap objects (expected < 20)",
        output.heap_count
    );

    // Verify expected ref counts
    // `a` is the last self-referencing list (refcount 2: variable + self-reference)
    // `result` is a simple list (refcount 1: just the variable)
    assert_eq!(
        output.counts.get("a"),
        Some(&2),
        "self-referencing list should have refcount 2"
    );
    assert_eq!(
        output.counts.get("result"),
        Some(&1),
        "result list should have refcount 1"
    );
}

#[test]
fn time_limit_exceeded() {
    // Create a long-running loop using for + range (while isn't implemented yet)
    // Use a very large range to ensure it runs long enough to hit the time limit
    let code = r"
x = 0
for i in range(100000000):
    x = x + 1
x
";
    let mut ex = MontyRun::new(code.to_owned(), "test.py", vec![], CompileOptions::default()).unwrap();

    // Set a short time limit
    let limits = ResourceLimits::default().max_feed_duration(Duration::from_millis(50));
    let result = ex.run(vec![], ResourceTracker::new(limits), PrintWriter::Stdout);

    // Should fail due to time limit
    assert!(result.is_err(), "should exceed time limit");
    let exc = result.unwrap_err();
    assert_eq!(exc.exc_type(), ExcType::TimeoutError);
    assert!(
        exc.message().is_some_and(|m| m.contains("time limit exceeded")),
        "expected time limit error, got: {exc}"
    );
}

/// Nested one-entry Counters expand comparisons without reaching an iterator's clock poll.
#[test]
fn time_limit_covers_recursive_counter_comparisons() {
    for op in ["==", "!=", "<", "<=", ">", ">="] {
        let code =
            format!("from collections import Counter\nc = 1\nfor _ in range(22):\n    c = Counter(x=c)\nc {op} c");
        let mut run = MontyRun::new(code, "test.py", vec![], CompileOptions::default()).unwrap();
        let limits = ResourceLimits::default().max_feed_duration(Duration::from_millis(50));
        let start = ThreadTime::now();
        let error = run
            .run(vec![], ResourceTracker::new(limits), PrintWriter::Disabled)
            .expect_err("recursive Counter comparison must hit the deadline");
        let elapsed = start.elapsed();
        assert_eq!(error.exc_type(), ExcType::TimeoutError, "{op}");
        assert!(
            elapsed < Duration::from_secs(2),
            "{op}: comparison did not stop promptly"
        );
    }
}

/// Shared children multiply comparison work without reaching any one walk's polling interval.
#[test]
fn time_limit_covers_recursive_sequence_comparisons() {
    for (left, right) in [
        ("[a, a]", "[b, b]"),
        ("(a, a)", "(b, b)"),
        ("Pair(a, a)", "Pair(b, b)"),
        ("(a, a)", "Pair(b, b)"),
        ("deque([a, a])", "deque([b, b])"),
    ] {
        for op in ["==", "<"] {
            let code = format!(
                "from collections import deque, namedtuple\nPair = namedtuple('Pair', 'x y')\n\
                 a = b = float('nan')\nfor _ in range(24):\n    a, b = {left}, {right}\na {op} b"
            );
            let mut run = MontyRun::new(code, "test.py", vec![], CompileOptions::default()).unwrap();
            let limits = ResourceLimits::default().max_feed_duration(Duration::from_millis(50));
            let start = ThreadTime::now();
            let error = run
                .run(vec![], ResourceTracker::new(limits), PrintWriter::Disabled)
                .expect_err("recursive sequence comparison must hit the deadline");
            let elapsed = start.elapsed();
            assert_eq!(error.exc_type(), ExcType::TimeoutError, "{left} {op} {right}");
            assert!(
                elapsed < Duration::from_millis(500),
                "{left} {op} {right}: comparison did not stop promptly ({elapsed:?})"
            );
        }
    }
}

#[test]
fn short_print_conversions_share_a_dispatch_checkpoint() {
    let mut repl = MontyRepl::new("test.py", ResourceTracker::default(), CompileOptions::default());
    repl.feed_run(
        "from functools import partial\nclass Item:\n    def __str__(self):\n        return '.'\nprint_items = partial(print, *([Item()] * 512), sep='', end='')",
        vec![],
        PrintWriter::Disabled,
    )
    .unwrap();

    repl.tracker_mut().set_max_feed_duration(Duration::from_nanos(1));
    let mut output = String::new();
    let exc = repl
        .feed_run("print_items()", vec![], PrintWriter::collect_string(&mut output))
        .unwrap_err();
    assert_eq!(exc.exc_type(), ExcType::TimeoutError);
    assert!((1..512).contains(&output.len()), "printed {} items", output.len());
}

/// Smart unions and shared children multiply work without approaching the
/// native depth cap. The validator must poll the clock without Python frames.
#[test]
fn time_limit_covers_pydantic_union_validation() {
    let mut repl = MontyRepl::new("test.py", ResourceTracker::default(), CompileOptions::default());
    repl.feed_run(
        r"
from dataclasses import dataclass
from pydantic import TypeAdapter

@dataclass
class Node:
    children: list['Node'] | tuple['Node', ...]

node = {'children': []}
for _ in range(12):
    node = {'children': [node, node]}
adapter = TypeAdapter(Node)
",
        vec![],
        PrintWriter::Disabled,
    )
    .unwrap();

    repl.tracker_mut().set_max_feed_duration(Duration::from_millis(50));
    let start = ThreadTime::now();
    let exc = repl
        .feed_run("adapter.validate_python(node)", vec![], PrintWriter::Disabled)
        .expect_err("should exceed time limit");
    assert_eq!(exc.exc_type(), ExcType::TimeoutError);
    assert!(
        start.elapsed() < Duration::from_secs(2),
        "the validator should notice the limit promptly, took {:?}",
        start.elapsed()
    );
}

/// The serializers write a shared container once per reference, so a few dozen
/// lists doubling each other mean billions of writes with no Python frame in
/// between: the serializer polls the clock itself.
#[test]
fn time_limit_covers_pydantic_serialization() {
    for dump in ["dump_python(x)", "dump_python(x, mode='json')", "dump_json(x)"] {
        let code = format!(
            "from typing import Any\nfrom pydantic import TypeAdapter\nx = []\nfor _ in range(32):\n    x = [x, x]\nTypeAdapter(Any).{dump}\n"
        );
        let mut ex = MontyRun::new(code, "test.py", vec![], CompileOptions::default()).unwrap();
        let limits = ResourceLimits::default().max_feed_duration(Duration::from_millis(50));
        let start = ThreadTime::now();
        let result = ex.run(vec![], ResourceTracker::new(limits), PrintWriter::Stdout);
        let exc = result.expect_err("should exceed time limit");
        assert_eq!(exc.exc_type(), ExcType::TimeoutError, "{dump}");
        assert!(
            start.elapsed() < Duration::from_secs(2),
            "{dump} should notice the limit promptly, took {:?}",
            start.elapsed()
        );
    }
}

/// A generic alias that names another twice is walked once per reference, so
/// doubling `tuple[h, h]` builds exponentially many validators: the builder polls the clock.
#[test]
fn time_limit_covers_pydantic_schema_building() {
    let code = "from pydantic import TypeAdapter\nh = int\nfor _ in range(40):\n    h = tuple[h, h]\nTypeAdapter(h)\n";
    let mut ex = MontyRun::new(code.to_owned(), "test.py", vec![], CompileOptions::default()).unwrap();
    let limits = ResourceLimits::default().max_feed_duration(Duration::from_millis(50));
    let start = ThreadTime::now();
    let exc = ex
        .run(vec![], ResourceTracker::new(limits), PrintWriter::Stdout)
        .expect_err("should exceed time limit");
    assert_eq!(exc.exc_type(), ExcType::TimeoutError);
    assert!(
        start.elapsed() < Duration::from_secs(2),
        "the builder should notice the limit promptly, took {:?}",
        start.elapsed()
    );
}

/// `from_exception_data` takes any number of line errors: copying, snapshotting
/// and rendering them poll the clock, so the call itself raises rather than the
/// next instruction after it.
#[test]
fn time_limit_covers_pydantic_from_exception_data() {
    let code = "from pydantic import ValidationError\nlines = [{'type': 'missing', 'loc': (), 'input': None}] * 150_000\nValidationError.from_exception_data('T', lines)\nprint('reached')\n";
    let mut ex = MontyRun::new(code.to_owned(), "test.py", vec![], CompileOptions::default()).unwrap();
    let limits = ResourceLimits::default().max_feed_duration(Duration::from_millis(50));
    let mut output = String::new();
    let exc = ex
        .run(
            vec![],
            ResourceTracker::new(limits),
            PrintWriter::collect_string(&mut output),
        )
        .expect_err("should exceed time limit");
    assert_eq!(exc.exc_type(), ExcType::TimeoutError);
    assert_eq!(output, "");
}

/// A wide `indent` is written in chunks with the clock polled between them.
#[test]
fn time_limit_covers_pydantic_dump_json_indent() {
    let code = "from pydantic import TypeAdapter\nTypeAdapter(list[int]).dump_json([1], indent=200_000_000)\nprint('reached')\n";
    let mut ex = MontyRun::new(code.to_owned(), "test.py", vec![], CompileOptions::default()).unwrap();
    let limits = ResourceLimits::default().max_feed_duration(Duration::from_millis(50));
    let mut output = String::new();
    let exc = ex
        .run(
            vec![],
            ResourceTracker::new(limits),
            PrintWriter::collect_string(&mut output),
        )
        .expect_err("should exceed time limit");
    assert_eq!(exc.exc_type(), ExcType::TimeoutError);
    assert_eq!(output, "");
}

/// Each keyword argument to a namedtuple scans its field names, so many
/// unknown keys against many fields is quadratic work inside one call: the
/// argument walk polls the clock.
#[test]
fn time_limit_covers_pydantic_namedtuple_arguments() {
    let code = r"
from collections import namedtuple
from pydantic import TypeAdapter
P = namedtuple('P', ['f%d' % i for i in range(3000)])
TypeAdapter(P).validate_python(dict.fromkeys(['z%d' % i for i in range(300_000)]))
";
    let mut ex = MontyRun::new(code.to_owned(), "test.py", vec![], CompileOptions::default()).unwrap();
    let limits = ResourceLimits::default().max_feed_duration(Duration::from_millis(1500));
    let start = ThreadTime::now();
    let exc = ex
        .run(vec![], ResourceTracker::new(limits), PrintWriter::Stdout)
        .expect_err("should exceed time limit");
    assert_eq!(exc.exc_type(), ExcType::TimeoutError);
    assert!(
        start.elapsed() < Duration::from_secs(3),
        "the argument walk should notice the limit promptly, took {:?}",
        start.elapsed()
    );
}

/// A streamed JSON array longer than a fixed tuple is walked to the end for
/// the error's `actual_length`, so that walk polls the clock.
#[test]
fn time_limit_covers_pydantic_tuple_length_count() {
    let code = r"
from pydantic import TypeAdapter
TypeAdapter(tuple[()]).validate_json('[' + '0,' * 20_000_000 + '0]')
";
    let mut ex = MontyRun::new(code.to_owned(), "test.py", vec![], CompileOptions::default()).unwrap();
    let limits = ResourceLimits::default().max_feed_duration(Duration::from_millis(500));
    let start = ThreadTime::now();
    let exc = ex
        .run(vec![], ResourceTracker::new(limits), PrintWriter::Stdout)
        .expect_err("should exceed time limit");
    assert_eq!(exc.exc_type(), ExcType::TimeoutError);
    assert!(
        start.elapsed() < Duration::from_secs(2),
        "the length count should notice the limit promptly, took {:?}",
        start.elapsed()
    );
}

/// A tuple dict key shared within itself is rendered once per reference in
/// JSON mode, so key rendering polls the clock like values do.
#[test]
fn time_limit_covers_pydantic_tuple_keys() {
    for dump in ["dump_python(x, mode='json')", "dump_json(x)"] {
        let code = format!(
            "from typing import Any\nfrom pydantic import TypeAdapter\nk = ()\nfor _ in range(40):\n    k = (k, k)\nx = {{k: 1}}\nTypeAdapter(Any).{dump}\n"
        );
        let mut ex = MontyRun::new(code, "test.py", vec![], CompileOptions::default()).unwrap();
        let limits = ResourceLimits::default().max_feed_duration(Duration::from_millis(50));
        let start = ThreadTime::now();
        let exc = ex
            .run(vec![], ResourceTracker::new(limits), PrintWriter::Stdout)
            .expect_err("should exceed time limit");
        assert_eq!(exc.exc_type(), ExcType::TimeoutError, "{dump}");
        assert!(
            start.elapsed() < Duration::from_secs(2),
            "{dump} should notice the limit promptly, took {:?}",
            start.elapsed()
        );
    }
}

/// A `ValidationError` snapshots its inputs under one budget per exception, so
/// a shared sub-list, decimal or namedtuple repeated across the input and across
/// line errors is cut off with `'...'` instead of being copied once per reference.
#[test]
fn pydantic_error_snapshots_share_one_budget() {
    let code = r"
from pydantic import TypeAdapter, ValidationError
big = list(range(5000))
try:
    TypeAdapter(int).validate_python([big] * 3000)
except ValidationError as e:
    whole = e.errors()[0]['input']
try:
    TypeAdapter(list[int]).validate_python([big] * 3000)
except ValidationError as e:
    lines = e.errors()
from collections import namedtuple
from decimal import Decimal
Wide = namedtuple('Wide', ['a' * 100_000])
for shared in [Decimal('1' * 4000), Wide(1)]:
    try:
        TypeAdapter(int).validate_python([shared] * 3000)
    except ValidationError as e:
        texts = e.errors()[0]['input']
    assert len(texts) < 2000, len(texts)
    assert texts[-1] == '...', texts[-1]
(len(whole), whole[0] == big, whole[-1], len(lines), lines[0]['input'] == big, lines[-1]['input'])
";
    let mut ex = MontyRun::new(code.to_owned(), "test.py", vec![], CompileOptions::default()).unwrap();
    let limits = ResourceLimits::default().max_feed_duration(Duration::from_secs(5));
    let result = ex
        .run(vec![], ResourceTracker::new(limits), PrintWriter::Stdout)
        .unwrap();
    assert_eq!(
        result,
        MontyObject::tuple(vec![
            MontyObject::int(8),
            MontyObject::bool(true),
            MontyObject::string("..."),
            MontyObject::int(3000),
            MontyObject::bool(true),
            MontyObject::string("..."),
        ])
    );
}

/// `DictReader` skips blank rows in a native loop over the source, which must poll the
/// clock: an endless source of blank lines never reaches a Python-level checkpoint.
#[test]
fn time_limit_covers_csv_blank_row_skipping() {
    let code = r"
import csv
import itertools
next(csv.DictReader(itertools.repeat(''), fieldnames=['a']))
";
    let mut ex = MontyRun::new(code.to_owned(), "test.py", vec![], CompileOptions::default()).unwrap();
    let limits = ResourceLimits::default().max_feed_duration(Duration::from_millis(50));
    let exc = ex
        .run(vec![], ResourceTracker::new(limits), PrintWriter::Stdout)
        .unwrap_err();
    assert_eq!(exc.exc_type(), ExcType::TimeoutError);
}

/// The streaming `writerows()` loops feed a non-file target from a native loop, which
/// polls through its retained iterator view; a `write` that is a builtin never runs a
/// frame, so nothing else would check the clock.
#[test]
fn time_limit_covers_csv_streaming_writerows() {
    for code in [
        "import csv\nimport itertools\nclass Sink:\n    pass\nsink = Sink()\nsink.write = len\ncsv.writer(sink).writerows(itertools.repeat([]))\n",
        "import csv\nimport itertools\nclass Sink:\n    pass\nsink = Sink()\nsink.write = len\ncsv.DictWriter(sink, ['a']).writerows(itertools.repeat({}))\n",
    ] {
        let mut ex = MontyRun::new(code.to_owned(), "test.py", vec![], CompileOptions::default()).unwrap();
        let limits = ResourceLimits::default().max_feed_duration(Duration::from_millis(50));
        let exc = ex
            .run(vec![], ResourceTracker::new(limits), PrintWriter::Stdout)
            .unwrap_err();
        assert_eq!(exc.exc_type(), ExcType::TimeoutError, "{code}");
    }
}

/// A field with no special character is scanned as one run: too few rows for the
/// per-row poll and a single run per field would otherwise never read the clock. The
/// turn's closing check raises either way, so the elapsed time is what proves the poll:
/// the rows take tens of seconds to format in full.
#[test]
fn time_limit_covers_csv_long_ordinary_fields() {
    let code = "import csv\nclass Sink:\n    pass\nsink = Sink()\nsink.write = len\ncsv.writer(sink).writerows([['x' * 10_000_000]] * 60)\n";
    let mut ex = MontyRun::new(code.to_owned(), "test.py", vec![], CompileOptions::default()).unwrap();
    let limits = ResourceLimits::default().max_feed_duration(Duration::from_millis(50));
    let start = ThreadTime::now();
    let result = ex.run(vec![], ResourceTracker::new(limits), PrintWriter::Stdout);
    let elapsed = start.elapsed();
    assert_eq!(result.unwrap_err().exc_type(), ExcType::TimeoutError);
    assert!(
        elapsed < Duration::from_secs(2),
        "formatting should stop at the first poll past the limit, took {elapsed:?}"
    );
}

/// A user `__repr__` run to export a result or an external call's argument
/// counts towards the time limits, although the export follows the run loop.
#[test]
fn time_limit_covers_export_repr() {
    let repr_class = "import functools\nclass R:\n    def __repr__(self):\n        for _ in range(10**7):\n            pass\n        return 'r'\n";
    for tail in ["functools.partial(print, R())", "add(functools.partial(print, R()))"] {
        let code = format!("{repr_class}{tail}");
        let run = MontyRun::new(code, "test.py", vec![], CompileOptions::default()).unwrap();
        let limits = ResourceLimits::default().max_feed_duration(Duration::from_millis(50));
        let progress = run.start(vec![], ResourceTracker::new(limits), PrintWriter::Stdout);
        let exc = progress.and_then(resolve_name_lookups).map(|_| ()).unwrap_err();
        assert_eq!(exc.exc_type(), ExcType::TimeoutError, "{tail}");
    }
}

#[test]
fn time_limit_not_exceeded() {
    // Simple code that runs quickly
    let code = "x = 1 + 2\nx";
    let mut ex = MontyRun::new(code.to_owned(), "test.py", vec![], CompileOptions::default()).unwrap();

    // Set a generous time limit
    let limits = ResourceLimits::default().max_feed_duration(Duration::from_secs(5));
    let result = ex.run(vec![], ResourceTracker::new(limits), PrintWriter::Stdout);

    // Should succeed
    assert!(result.is_ok(), "should not exceed time limit");
}

#[test]
fn run_without_limits_succeeds() {
    // Verify that run() still works (no limits)
    let code = r"
result = []
for i in range(100):
    result.append(str(i))
len(result)
";
    let mut ex = MontyRun::new(code.to_owned(), "test.py", vec![], CompileOptions::default()).unwrap();

    // Standard run should succeed
    let result = ex.run_no_limits(vec![]);
    assert!(result.is_ok(), "standard run should succeed");
}

#[test]
#[cfg(feature = "ref-count-return")]
fn gc_interval_triggers_collection() {
    // This test verifies that the built-in GC interval still triggers
    // collection on real reference cycles even when no custom tracker
    // interval is supplied. A sufficiently large number of cycles forces
    // collection here.
    let code = r"
result = 'done'
for i in range(210000):
    a = []
    a.append(a)
result
";
    let mut ex = MontyRun::new(code.to_owned(), "test.py", vec![], CompileOptions::default()).unwrap();

    let output = ex
        .run_ref_counts(vec![])
        .expect("should succeed with GC enabled on cycles");

    assert_eq!(output.value, MontyObject::string("done".to_owned()));
    assert!(
        output.allocations_since_gc < 100_000,
        "default GC interval should have triggered collection: allocations_since_gc = {}",
        output.allocations_since_gc
    );
    // Expected remaining cycles × 2, with a little slack.
    assert!(
        output.heap_count <= 20_000,
        "GC should collect most unreachable list cycles: {} heap objects",
        output.heap_count
    );
}

#[test]
#[cfg(feature = "ref-count-return")]
fn gc_interval_limit_is_respected() {
    // This test verifies that a custom GC interval is actually used instead
    // of the built-in default. We create self-referencing list cycles so GC
    // is eligible to run, then assert that a small configured interval
    // causes a collection before the default 100,000-allocation threshold.
    let code = r"
for i in range(25):
    a = []
    a.append(a)
result = 'done'
result
";
    let mut ex = MontyRun::new(code.to_owned(), "test.py", vec![], CompileOptions::default()).unwrap();

    let limits = ResourceLimits::default().gc_interval(10);
    let output = ex
        .run_ref_counts_with_tracker(vec![], ResourceTracker::new(limits))
        .expect("should succeed with custom GC interval");

    assert_eq!(output.value, MontyObject::string("done".to_owned()));
    assert!(
        output.allocations_since_gc < 10,
        "configured GC interval should trigger collections before the default; allocations_since_gc = {}",
        output.allocations_since_gc
    );
    // Expected remaining cycles × 2, with a little slack.
    assert!(
        output.heap_count <= 10,
        "GC should collect most unreachable list cycles: {} heap objects",
        output.heap_count
    );
}

// === Timeout enforcement in builtin iteration loops ===
// These tests verify that the time limits are enforced inside Rust-side loops
// within builtin functions. Builtins like sum(), sorted(), min(), max() run Rust
// loops entirely within a single bytecode instruction, so they would otherwise
// bypass the VM's dispatch checkpoint entirely. Python iterator advancement and
// the other non-iterator loops therefore poll the tracker themselves, amortized
// via `check_time_every` / `check_memory_time_every`.

/// Helper: runs code with a short time limit and asserts it produces a TimeoutError promptly.
fn assert_timeout_in_builtin(code: &str, label: &str) {
    let mut ex = MontyRun::new(code.to_owned(), "test.py", vec![], CompileOptions::default()).unwrap();

    let limits = ResourceLimits::default().max_feed_duration(Duration::from_millis(100));
    let start = ThreadTime::now();
    let result = ex.run(vec![], ResourceTracker::new(limits), PrintWriter::Stdout);
    let elapsed = start.elapsed();

    assert!(result.is_err(), "{label}: should exceed time limit");
    let exc = result.unwrap_err();
    assert_eq!(
        exc.exc_type(),
        ExcType::TimeoutError,
        "{label}: expected TimeoutError, got: {exc}"
    );
    assert!(
        elapsed < Duration::from_secs(2),
        "{label}: should terminate promptly, took {elapsed:?}"
    );
}

/// Test that `sum(range(huge))` respects the time limit.
///
/// `sum()` iterates via `for_next()`, which polls the time limit every 64th step.
/// A dict walk polls the clock by entries yielded, not by slot. With every
/// even slot tombstoned the slot only takes even values, so a poll keyed on it
/// never fired and nested comparisons ran unbounded past the time limit.
#[test]
fn timeout_in_dict_comparison_over_tombstones() {
    let code = "
def build(depth):
    child = 0
    for _ in range(depth):
        d = {i: child for i in range(128)}
        for i in range(0, 128, 2):
            d.pop(i)
        child = d
    return child

build(5) == build(5)
";
    assert_timeout_in_builtin(code, "dict comparison over tombstones");
}

#[test]
fn timeout_in_sum_builtin() {
    assert_timeout_in_builtin("sum(range(10**18))", "sum(range(10**18))");
}

/// Math aggregations must interrupt infinite iterators while inside one native call.
#[test]
fn timeout_in_math_aggregations() {
    for expression in [
        "math.prod(itertools.repeat(1))",
        "math.fsum(itertools.repeat(1.0))",
        "math.dist(itertools.repeat(0), [])",
        "math.dist([], itertools.repeat(0))",
        "math.sumprod(itertools.repeat(1), itertools.repeat(1))",
        "math.sumprod(itertools.repeat(1.0), itertools.repeat(1.0))",
    ] {
        assert_timeout_in_builtin(&format!("import math\nimport itertools\n{expression}"), expression);
    }
}

/// Three-argument `pow` past the unpolled work threshold polls the time limit
/// between exponent bits instead of running `num-bigint`'s `modpow` to completion.
#[test]
fn timeout_in_three_arg_pow() {
    assert_timeout_in_builtin(
        "pow(3, 1 << 200000, (1 << 4096) + 1)",
        "pow(3, 1 << 200000, (1 << 4096) + 1)",
    );
}

/// Consecutive Fibonacci numbers keep Euclid's algorithm running for many steps.
#[test]
fn timeout_in_modular_inverse() {
    let code = "
def fib_pair(n):
    if n == 0:
        return 0, 1
    a, b = fib_pair(n // 2)
    c = a * (2 * b - a)
    d = a * a + b * b
    return (d, c + d) if n % 2 else (c, d)

base, modulus = fib_pair(500_000)
interrupt()
pow(base, -1, modulus)
";
    let run = MontyRun::new(code.to_owned(), "test.py", vec![], CompileOptions::default()).unwrap();
    let progress = run
        .start(vec![], ResourceTracker::default(), PrintWriter::Stdout)
        .unwrap();
    let mut call = resolve_name_lookups(progress).unwrap().into_function_call().unwrap();
    call.tracker_mut().set_max_feed_duration(Duration::from_millis(100));
    let started = ThreadTime::now();
    let result = call.resume(MontyObject::none(), PrintWriter::Stdout);
    let elapsed = started.elapsed();
    assert_eq!(result.unwrap_err().exc_type(), ExcType::TimeoutError);
    assert!(elapsed < Duration::from_secs(2), "inverse took {elapsed:?}");
}

/// Test that `list(range(huge))` respects the time limit.
///
/// The `list()` constructor drains its concrete Python iterator.
#[test]
fn timeout_in_list_constructor() {
    assert_timeout_in_builtin("list(range(10**18))", "list(range(10**18))");
}

/// Calibrate parsing separately so this measures traversal polling, not host speed.
#[test]
fn timeout_in_str_format_field_access_chain() {
    let pause_at_interrupt = |code: &str| {
        let run = MontyRun::new(code.to_owned(), "test.py", vec![], CompileOptions::default()).unwrap();
        let progress = run
            .start(vec![], ResourceTracker::default(), PrintWriter::Stdout)
            .unwrap();
        let call = resolve_name_lookups(progress)
            .unwrap()
            .into_function_call()
            .expect("interrupt call");
        assert_eq!(call.function_name, "interrupt");
        call
    };

    let scan_code = r"
template = '{missing' + '.x' * 1_500_000 + '}'
interrupt()
template.format()
";
    let scan_call = pause_at_interrupt(scan_code);
    let scan_started = ThreadTime::now();
    let scan_result = scan_call.resume(MontyObject::none(), PrintWriter::Stdout);
    let scan_elapsed = scan_started.elapsed();
    assert_eq!(scan_result.unwrap_err().exc_type(), ExcType::KeyError);
    let traversal_budget = scan_elapsed.saturating_mul(3);

    let code = r"
class Value:
    pass

value = Value()
value.x = value
template = '{0' + '.x' * 1_500_000 + '}'
interrupt()
template.format(value)
";
    let mut call = pause_at_interrupt(code);

    call.tracker_mut().set_max_feed_duration(traversal_budget);
    let started = ThreadTime::now();
    let result = call.resume(MontyObject::none(), PrintWriter::Stdout);
    let elapsed = started.elapsed();

    let exc = result.expect_err("field traversal should exceed the time limit");
    assert_eq!(exc.exc_type(), ExcType::TimeoutError);
    assert!(
        elapsed < traversal_budget.saturating_mul(4),
        "field traversal should terminate promptly, took {elapsed:?}"
    );
}

/// Covers all four substring scanners; `index`/`rindex` share theirs with
/// `find`/`rfind`.
const BYTES_SEARCH_EXPRS: &[&str] = &[
    "needle in haystack",
    "haystack.find(needle)",
    "haystack.rfind(needle)",
    "haystack.count(needle)",
    "haystack.split(needle)",
    "haystack.rsplit(needle)",
    "haystack.replace(needle, b'')",
    "haystack.partition(needle)",
    "haystack.rpartition(needle)",
];

/// Runs `expr` with `haystack`/`needle` bound, under `limits`.
fn run_bytes_search(expr: &str, haystack: Vec<u8>, needle: Vec<u8>, limits: ResourceLimits) -> BytesSearchOutcome {
    let mut run = MontyRun::new(
        expr.to_owned(),
        "test.py",
        vec!["haystack".to_owned(), "needle".to_owned()],
        CompileOptions::default(),
    )
    .unwrap();

    let start = ThreadTime::now();
    let result = run.run(
        vec![MontyObject::bytes(haystack), MontyObject::bytes(needle)],
        ResourceTracker::new(limits),
        PrintWriter::Stdout,
    );
    BytesSearchOutcome {
        elapsed: start.elapsed(),
        result,
    }
}

/// What a `bytes` search returned, and how long it took.
struct BytesSearchOutcome {
    elapsed: Duration,
    result: Result<MontyObject, MontyException>,
}

/// Worst case for a naive `windows()` scan: every offset compares the full
/// needle before failing on its last byte.
fn near_match_inputs(haystack_len: usize, needle_len: usize) -> (Vec<u8>, Vec<u8>) {
    let mut needle = vec![b'a'; needle_len];
    *needle.last_mut().unwrap() = b'b';
    (vec![b'a'; haystack_len], needle)
}

/// Near-matching probes must not blow up quadratically.
///
/// A naive scan takes ~800ms on these inputs, a linear one microseconds; the
/// generous budget keeps the timing assertion robust on loaded CI.
#[test]
fn bytes_search_is_not_quadratic() {
    for expr in BYTES_SEARCH_EXPRS {
        let (haystack, needle) = near_match_inputs(1_000_000, 50_000);
        let outcome = run_bytes_search(expr, haystack, needle, ResourceLimits::default());

        assert!(
            outcome.result.is_ok(),
            "{expr}: expected success, got {:?}",
            outcome.result
        );
        assert!(
            outcome.elapsed < Duration::from_millis(300),
            "{expr}: took {:?}, expected a linear scan",
            outcome.elapsed
        );
    }
}

/// Runs `code` over one `data` argument of `size` bytes under `limits`.
fn run_over_bytes(code: &str, size: usize, limits: ResourceLimits) -> (Duration, Result<MontyObject, MontyException>) {
    let mut run = MontyRun::new(
        code.to_owned(),
        "test.py",
        vec!["data".to_owned()],
        CompileOptions::default(),
    )
    .unwrap();
    let start = ThreadTime::now();
    let result = run.run(
        vec![MontyObject::bytes(vec![b'a'; size])],
        ResourceTracker::new(limits),
        PrintWriter::Stdout,
    );
    (start.elapsed(), result)
}

/// Hashing polls the deadline once per input chunk, so a large `update()` is
/// interrupted instead of running to completion.
#[test]
fn timeout_in_hashing() {
    let limits = ResourceLimits::default().max_feed_duration(Duration::from_millis(20));
    let (elapsed, result) = run_over_bytes(
        "import hashlib\nhashlib.sha3_512(data).hexdigest()",
        128 * 1024 * 1024,
        limits,
    );
    let exc = result.expect_err("expected the time limit to fire");
    assert_eq!(exc.exc_type(), ExcType::TimeoutError);
    assert!(
        elapsed < Duration::from_secs(2),
        "should terminate promptly, took {elapsed:?}"
    );
}

/// PBKDF2 absorbs the salt once, so a large salt costs one pass however many
/// output blocks are derived.
#[test]
fn pbkdf2_hashes_the_salt_once() {
    let limits = ResourceLimits::default().max_feed_duration(Duration::from_secs(5));
    let (_, result) = run_over_bytes(
        "import hashlib\nlen(hashlib.pbkdf2_hmac('sha256', b'p', data, 1, dklen=4096))",
        8 * 1024 * 1024,
        limits,
    );
    assert_eq!(result.unwrap(), MontyObject::int(4096));
}

/// Bytes searches must remain interruptible by the time limit.
///
/// The haystack is large enough that even a linear scan outlives the budget.
#[test]
fn timeout_in_bytes_search() {
    for expr in BYTES_SEARCH_EXPRS {
        let (haystack, needle) = near_match_inputs(64 * 1024 * 1024, 4096);
        let limits = ResourceLimits::default().max_feed_duration(Duration::from_millis(1));
        let outcome = run_bytes_search(expr, haystack, needle, limits);

        let exc = outcome
            .result
            .expect_err(&format!("{expr}: expected the time limit to fire"));
        assert_eq!(exc.exc_type(), ExcType::TimeoutError, "{expr}");
        assert!(
            outcome.elapsed < Duration::from_secs(2),
            "{expr}: should terminate promptly, took {:?}",
            outcome.elapsed
        );
    }
}

/// Test that a bounded `deque * n` repetition respects the time limit mid-build.
///
/// `repeat_deque` clones into a Rust-side loop that polls `check_time()`. Beyond
/// enforcing the limit, a timeout must release the clones built so far — the
/// heap-ref element makes a leak observable (it panics under memory-model-checks).
#[test]
fn timeout_in_bounded_deque_repeat() {
    assert_timeout_in_builtin(
        "from collections import deque\ndeque([[1]], maxlen=10**9) * 10**9",
        "deque(maxlen=10**9) * 10**9",
    );
}

/// Test that `sorted(range(huge))` respects the time limit.
///
/// `sorted()` first collects items via `for_next()`, then sorts. The collection
/// phase alone should trigger the timeout for very large ranges.
#[test]
fn timeout_in_sorted_builtin() {
    assert_timeout_in_builtin("sorted(range(10**18))", "sorted(range(10**18))");
}

#[test]
fn timeout_in_sorted_list_and_tuple_copy() {
    let mut repl = MontyRepl::new("test.py", ResourceTracker::default(), CompileOptions::default());
    repl.feed_run("x = [1] * 20_000\nt = (1,) * 20_000", vec![], PrintWriter::Stdout)
        .expect("list and tuple should build without a limit");

    repl.tracker_mut().set_max_feed_duration(Duration::from_nanos(1));
    let exc = repl
        .feed_run("sorted(x)", vec![], PrintWriter::Stdout)
        .expect_err("sorted(list) must hit the time limit");
    assert_eq!(exc.exc_type(), ExcType::TimeoutError);

    repl.tracker_mut().set_max_feed_duration(Duration::from_nanos(1));
    let exc = repl
        .feed_run("sorted(t)", vec![], PrintWriter::Stdout)
        .expect_err("sorted(tuple) must hit the time limit");
    assert_eq!(exc.exc_type(), ExcType::TimeoutError);
}

#[test]
fn memory_preflight_in_sorted_list_and_tuple_copy() {
    let mut repl = MontyRepl::new("test.py", ResourceTracker::default(), CompileOptions::default());
    repl.feed_run("x = [1] * 20_000\nt = (1,) * 20_000", vec![], PrintWriter::Stdout)
        .expect("list and tuple should build without a limit");

    *repl.tracker_mut() = ResourceTracker::new(ResourceLimits::default().max_memory(10_000 * 16 + 8));
    let exc = repl
        .feed_run("sorted(x)", vec![], PrintWriter::Stdout)
        .expect_err("sorted(list) must hit memory preflight");
    assert_eq!(exc.exc_type(), ExcType::MemoryError);

    *repl.tracker_mut() = ResourceTracker::new(ResourceLimits::default().max_memory(10_000 * 16 + 8));
    let exc = repl
        .feed_run("sorted(t)", vec![], PrintWriter::Stdout)
        .expect_err("sorted(tuple) must hit memory preflight");
    assert_eq!(exc.exc_type(), ExcType::MemoryError);
}

/// Test that `min(range(huge))` respects the time limit.
///
/// `min()` with a single iterable argument iterates via `for_next()`.
#[test]
fn timeout_in_min_builtin() {
    assert_timeout_in_builtin("min(range(10**18))", "min(range(10**18))");
}

/// Test that `max(range(huge))` respects the time limit.
///
/// `max()` with a single iterable argument iterates via `for_next()`.
#[test]
fn timeout_in_max_builtin() {
    assert_timeout_in_builtin("max(range(10**18))", "max(range(10**18))");
}

/// Test that `all(range(huge))` respects the time limit.
///
/// `all()` iterates via `for_next()` and only short-circuits on falsy values.
/// `range(1, 10**18)` produces only truthy values so it keeps iterating.
#[test]
fn timeout_in_all_builtin() {
    assert_timeout_in_builtin("all(range(1, 10**18))", "all(range(1, 10**18))");
}

/// Test that `enumerate(range(huge))` iteration respects the time limit.
///
/// `enumerate()` creates tuples on each iteration via `for_next()`.
#[test]
fn timeout_in_any_builtin() {
    // range(0, 1) repeated via a for loop calling any on each chunk isn't ideal,
    // but we can test with a large range starting from 0 where only first element is falsy
    // Actually, any(range(10**18)) will return True immediately because range starts at 0
    // which is falsy, but 1 is truthy. So any() returns True after checking 0, 1.
    // Instead, we need a different approach - just use the for_next timeout via enumerate.
    assert_timeout_in_builtin("list(enumerate(range(10**18)))", "enumerate(range(10**18))");
}

/// Test that `tuple(range(huge))` respects the time limit.
///
/// The `tuple()` constructor drains its concrete Python iterator.
#[test]
fn timeout_in_tuple_constructor() {
    assert_timeout_in_builtin("tuple(range(10**18))", "tuple(range(10**18))");
}

/// Test that `' '.join(...)` iteration respects the time limit.
///
/// `str.join()` collects items from the iterable via `for_next()`.
#[test]
fn timeout_in_str_join() {
    assert_timeout_in_builtin("' '.join(str(i) for i in range(10**18))", "str.join with generator");
}

/// Test that the sort comparison loop respects the time limit.
///
/// `x.sort()` sorts in place without an iterable collection or copy phase,
/// isolating the comparison loop which polls the time limit every 64th comparison.
#[test]
fn timeout_in_sorted_comparison_loop() {
    let mut repl = MontyRepl::new("test.py", ResourceTracker::default(), CompileOptions::default());
    repl.feed_run("x = list(range(10_000, 0, -1))", vec![], PrintWriter::Stdout)
        .expect("setup should succeed");
    repl.tracker_mut().set_max_feed_duration(Duration::from_nanos(1));
    let start = Instant::now();
    let exc = repl
        .feed_run("x.sort()", vec![], PrintWriter::Stdout)
        .expect_err("sort comparison loop must hit the time limit");
    let elapsed = start.elapsed();
    assert_eq!(exc.exc_type(), ExcType::TimeoutError);
    assert!(
        elapsed < Duration::from_secs(2),
        "should terminate promptly, took {elapsed:?}"
    );
}

/// Test that `[1] * 10_000_000` (list repetition) respects the time limit.
///
/// The sequence-repetition copy loop in `py_mult` polls the time limit every
/// 64th repetition, so a large multiplication cannot bypass the timeout.
#[test]
fn timeout_in_list_repetition() {
    assert_timeout_in_builtin("[1, 2, 3] * 10_000_000", "list repetition");
}

/// Test that `(1,) * 10_000_000` (tuple repetition) respects the time limit.
///
/// Same as list repetition but for tuples — both sequence-repetition paths in
/// `py_mult` now check the time limit.
#[test]
fn timeout_in_tuple_repetition() {
    assert_timeout_in_builtin("(1, 2, 3) * 10_000_000", "tuple repetition");
}

/// Test that comparing two large equal lists respects the time limit.
///
/// `List::py_eq_impl()` iterates element-wise comparing pairs. With large equal lists,
/// it must compare every element before returning True.
#[test]
fn timeout_in_list_equality() {
    let code = r"
a = list(range(10_000_000))
b = list(range(10_000_000))
a == b
";
    assert_timeout_in_builtin(code, "list equality");
}

/// Test that comparing two large equal dicts respects the time limit.
///
/// `Dict::py_eq_impl()` iterates all entries checking keys and values. With large equal
/// dicts, it must check every entry before returning True.
#[test]
fn timeout_in_dict_equality() {
    let code = r"
a = {i: i for i in range(10_000_000)}
b = {i: i for i in range(10_000_000)}
a == b
";
    assert_timeout_in_builtin(code, "dict equality");
}

/// Test that a dict/set probe restarted by a mutating `__eq__` respects the
/// time limit.
///
/// Every comparison adds another colliding key whose own `__eq__` does the same.
#[test]
fn timeout_in_mutating_lookup_probe() {
    let template = r"
busy = False


class Mutator:
    def __hash__(self):
        return 1

    def __eq__(self, other):
        global busy
        if not busy:
            busy = True
            ADD_MUTATOR
            busy = False
        return False


container = MAKE_CONTAINER
Mutator() in container
";
    let dict = template
        .replace("ADD_MUTATOR", "container[Mutator()] = 0")
        .replace("MAKE_CONTAINER", "{Mutator(): 0}");
    let set = template
        .replace("ADD_MUTATOR", "container.add(Mutator())")
        .replace("MAKE_CONTAINER", "{Mutator()}");
    assert_timeout_in_builtin(&dict, "dict probe restarted by __eq__");
    assert_timeout_in_builtin(&set, "set probe restarted by __eq__");
}

/// Missing lookups in a fully colliding container must not rescan their
/// already-compared candidates quadratically.
///
/// `H` instances hash constant and are never `eq_is_native`, so a missing
/// probe hands all N entries to the mutation-aware continuation, whose
/// seen-check must be O(1) — a linear scan makes each miss Θ(N²), and that
/// pass reaches no limit poll. Found lookups walk the same candidate chain
/// but never reach the continuation, so timing misses against finds on the
/// same container isolates exactly the continuation's cost — the ratio is
/// independent of machine speed, coverage instrumentation, and feature
/// flags. Measured: healthy ~1.2x, the old linear seen-scan ~4.2x. The 3x
/// threshold therefore sits closer to the regression than to a false alarm —
/// raise it and the test stops catching the bug.
#[test]
fn colliding_lookup_is_not_quadratic() {
    let build_template = r"
class H:
    def __hash__(self):
        return 1


container = MAKE_CONTAINER
for _ in range(800):
    ADD_ENTRY
";
    // 800 found lookups: same per-candidate machinery as the misses below
    // (every comparison still dispatches through the guarded snapshot loop),
    // but the probe ends at its match, before the continuation.
    let found_lookups = r"
for k in list(container):
    assert k in container
";
    // 400 misses, each comparing all 800 candidates and then entering the
    // continuation — in total the same number of comparisons as the finds.
    let missing_lookups = r"
probe = H()
for _ in range(400):
    assert probe not in container
";
    for (label, make_container, add_entry) in [
        ("dict", "{}", "container[H()] = 0"),
        ("set", "set()", "container.add(H())"),
    ] {
        let build = build_template
            .replace("MAKE_CONTAINER", make_container)
            .replace("ADD_ENTRY", add_entry);
        let mut repl = MontyRepl::new("test.py", ResourceTracker::default(), CompileOptions::default());
        repl.feed_run(&build, vec![], PrintWriter::Stdout)
            .unwrap_or_else(|e| panic!("{label}: build failed: {e}"));

        let start = ThreadTime::now();
        repl.feed_run(found_lookups, vec![], PrintWriter::Stdout)
            .unwrap_or_else(|e| panic!("{label}: found lookups failed: {e}"));
        let found_elapsed = start.elapsed();

        let start = ThreadTime::now();
        repl.feed_run(missing_lookups, vec![], PrintWriter::Stdout)
            .unwrap_or_else(|e| panic!("{label}: missing lookups failed: {e}"));
        let missing_elapsed = start.elapsed();

        assert!(
            missing_elapsed < found_elapsed * 3,
            "{label}: misses took {missing_elapsed:?} vs finds {found_elapsed:?}, expected linear seen-checks"
        );
    }
}

/// Builtins that collect heap values in a Rust loop polling the time limit.
///
/// Every piece is a heap value (split pieces are at least two characters, so not
/// interned; repeated items are lists), and a timeout part-way through must release
/// the pieces built so far: under memory-model-checks a leaked `Value::Ref` panics on
/// drop. `bytes.splitlines` was already guarded and stays as a regression check.
const PIECE_BUILDING_EXPRS: &[&str] = &[
    "('ab,' * 3_000_000).split(',')",
    "('ab,' * 3_000_000).rsplit(',')",
    "('ab\\n' * 3_000_000).splitlines()",
    "(b'ab ' * 3_000_000).split()",
    "(b'ab ' * 3_000_000).rsplit()",
    "(b'ab\\n' * 3_000_000).splitlines()",
    "[[1]] * 10_000_000",
    "([1],) * 10_000_000",
    "from collections import namedtuple\nnamedtuple('P', 'a')([1]) * 10_000_000",
];

/// A timeout while a builtin is still building its result releases the pieces built so far.
#[test]
fn timeout_mid_build_releases_pieces() {
    for expression in PIECE_BUILDING_EXPRS {
        assert_timeout_in_builtin(expression, expression);
    }
}

/// Test that `str.splitlines()` on a large string respects the time limit.
///
/// `str_splitlines()` scans the entire string for line endings in a while loop
/// that polls the limits every 64th line.
#[test]
fn timeout_in_str_splitlines() {
    let code = r"
s = 'a\n' * 5_000_000
s.splitlines()
";
    assert_timeout_in_builtin(code, "str.splitlines()");
}

/// A synchronous print sink that spends CPU once, without adding interpreter checkpoints.
struct CpuConsumingOutput {
    output: String,
    burn: Option<Duration>,
}

impl PrintWriterCallback for CpuConsumingOutput {
    fn stdout_write(&mut self, output: Cow<'_, str>) -> Result<(), MontyException> {
        if let Some(duration) = self.burn.take() {
            let cpu = ThreadTime::now();
            let wall = Instant::now();
            while cpu.elapsed() < duration {
                assert!(wall.elapsed() < Duration::from_secs(10), "CPU counter did not advance");
                spin_loop();
            }
        }
        self.output.push_str(&output);
        Ok(())
    }

    fn stdout_push(&mut self, output: char) -> Result<(), MontyException> {
        self.output.push(output);
        Ok(())
    }
}

/// A comparison walk must poll between callbacks, even if the intervening items are all native.
#[test]
fn timeout_in_deque_and_namedtuple_walks() {
    let mut repl = MontyRepl::new("test.py", ResourceTracker::default(), CompileOptions::default());
    repl.feed_run(
        "\
from collections import deque, namedtuple
class Begin:
    def __eq__(self, other):
        print('entered', end='')
        return other is None

x = b'x' * 4096
y = b'x' * 4096
assert x is not y
last = b'x' * 4095 + b'y'
left = [Begin()] + [x] * 128 + [last]
right = [None] + [y] * 129
a, b = deque(left), deque(right)
Wide = namedtuple('Wide', [f'f{i}' for i in range(len(left))])
p, q = Wide(*left), Wide(*right)
r = tuple(right)
",
        vec![],
        PrintWriter::Disabled,
    )
    .unwrap();

    let budget = Duration::from_millis(50);
    repl.tracker_mut().set_max_feed_duration(budget);
    for expr in [
        "a == b",
        "a < b",
        "p < q",
        "p < r",
        "last in a",
        "a.index(last)",
        "a.count(last)",
        "a.remove(last)",
    ] {
        let mut printed = CpuConsumingOutput {
            output: String::new(),
            burn: Some(budget * 2),
        };
        let exc = repl
            .feed_run(
                &format!("{expr}\nprint('missed', end='')"),
                vec![],
                PrintWriter::Callback(&mut printed),
            )
            .expect_err("the walk must stop before returning to Python");
        assert_eq!(exc.exc_type(), ExcType::TimeoutError, "{expr}: {exc}");
        assert_eq!(printed.output, "entered", "{expr}: expected timeout between callbacks");
    }
}

#[test]
fn timeout_on_entry_to_native_deque_copy_and_comparison() {
    let mut repl = MontyRepl::new("test.py", ResourceTracker::default(), CompileOptions::default());
    repl.feed_run(
        r"
from collections import deque
from copy import deepcopy

class Begin:
    def __deepcopy__(self, memo):
        print('entered', end='')
        return None

    def __lt__(self, other):
        print('entered', end='')
        return False

    def __iter__(self):
        print('missed', end='')
        return iter([1])

class End:
    def __deepcopy__(self, memo):
        print('missed', end='')
        return None

class Native:
    __lt__ = min

begin = Begin()
d = deque([begin, deque([None] * 62 + [End()])])
xs = [begin, begin, Native()]
",
        vec![],
        PrintWriter::Disabled,
    )
    .unwrap();

    let budget = Duration::from_millis(50);
    repl.tracker_mut().set_max_feed_duration(budget);
    for expr in ["deepcopy(d)", "min(xs)"] {
        let mut printed = CpuConsumingOutput {
            output: String::new(),
            burn: Some(budget * 2),
        };
        let exc = repl
            .feed_run(expr, vec![], PrintWriter::Callback(&mut printed))
            .unwrap_err();
        assert_eq!(exc.exc_type(), ExcType::TimeoutError, "{expr}");
        assert_eq!(printed.output, "entered", "{expr}");
    }
}

/// Native factories must time out even when none dispatch any bytecode.
#[test]
fn timeout_in_dataclass_default_factories() {
    const FIELDS: usize = 200;

    let mut repl = MontyRepl::new("test.py", ResourceTracker::default(), CompileOptions::default());
    let body = (0..FIELDS).fold(String::new(), |mut body, i| {
        let _ = writeln!(body, "    f{i}: int = field(default_factory=tick)");
        body
    });
    repl.feed_run(
        &format!(
            "from dataclasses import dataclass, field\nfrom functools import partial\ntick = partial(print, '.', end='')\n@dataclass\nclass Many:\n{body}"
        ),
        vec![],
        PrintWriter::Stdout,
    )
    .expect("the class should build without a limit");

    let budget = Duration::from_millis(50);
    repl.tracker_mut().set_max_feed_duration(budget);
    let mut printed = CpuConsumingOutput {
        output: String::new(),
        burn: Some(budget * 2),
    };
    let exc = repl
        .feed_run("Many()", vec![], PrintWriter::Callback(&mut printed))
        .expect_err("the factory loop must hit the time limit");
    assert_eq!(exc.exc_type(), ExcType::TimeoutError);
    // The poll fires on the interval's last index, before the factory it guards,
    // so anything near `FIELDS` means the loop never checked at all.
    assert_eq!(printed.output.len(), ResourceTracker::LOOP_CHECK_INTERVAL - 1);
}

#[test]
fn timeout_in_str_format_parser() {
    let mut repl = MontyRepl::new("test.py", ResourceTracker::default(), CompileOptions::default());
    repl.feed_run("template = '{' + 'x' * 20_000_000", vec![], PrintWriter::Stdout)
        .unwrap();

    let full_scan = fastest_of_attempts(|| {
        let start = ThreadTime::now();
        let exc = repl
            .feed_run("template.format()", vec![], PrintWriter::Stdout)
            .expect_err("an unterminated field must fail without a time limit");
        assert_eq!(exc.exc_type(), ExcType::ValueError);
        start.elapsed()
    });

    let elapsed = fastest_of_attempts(|| {
        repl.tracker_mut().set_max_feed_duration(full_scan / 10);
        let start = ThreadTime::now();
        let exc = repl
            .feed_run("template.format()", vec![], PrintWriter::Stdout)
            .expect_err("the format-string parser must hit the time limit");
        assert_eq!(exc.exc_type(), ExcType::TimeoutError);
        start.elapsed()
    });

    assert!(
        elapsed < full_scan / 2,
        "str.format() should stop during the scan; full scan {full_scan:?}, timed scan {elapsed:?}"
    );
}

/// An exhausted execution budget takes precedence over a missing format field.
#[test]
fn timeout_in_str_format_receiver_snapshot() {
    let mut repl = MontyRepl::new("test.py", ResourceTracker::default(), CompileOptions::default());
    repl.feed_run("template = '{missing}' + 'x' * 20_000_000", vec![], PrintWriter::Stdout)
        .unwrap();
    let exc = repl
        .feed_run("template.format()", vec![], PrintWriter::Stdout)
        .expect_err("the missing field must fail after snapshotting the receiver");
    assert_eq!(exc.exc_type(), ExcType::KeyError);

    let budget = Duration::from_millis(50);
    repl.tracker_mut().set_max_feed_duration(budget);
    let mut printed = CpuConsumingOutput {
        output: String::new(),
        burn: Some(budget * 2),
    };
    let exc = repl
        .feed_run(
            "print('start')\ntemplate.format()",
            vec![],
            PrintWriter::Callback(&mut printed),
        )
        .expect_err("formatting must hit the time limit before field lookup");
    assert_eq!(exc.exc_type(), ExcType::TimeoutError);
    assert_eq!(printed.output, "start\n");
}

#[test]
fn timeout_in_str_format_escaped_braces() {
    let mut repl = MontyRepl::new("test.py", ResourceTracker::default(), CompileOptions::default());
    repl.feed_run("template = '{{' * 5_000_000", vec![], PrintWriter::Stdout)
        .unwrap();

    let full_scan = fastest_of_attempts(|| {
        let start = ThreadTime::now();
        repl.feed_run("template.format()", vec![], PrintWriter::Stdout).unwrap();
        start.elapsed()
    });

    let elapsed = fastest_of_attempts(|| {
        repl.tracker_mut().set_max_feed_duration(full_scan / 10);
        let start = ThreadTime::now();
        let exc = repl
            .feed_run("template.format()", vec![], PrintWriter::Stdout)
            .expect_err("escaped braces must not bypass the time limit");
        assert_eq!(exc.exc_type(), ExcType::TimeoutError);
        start.elapsed()
    });

    assert!(
        elapsed < full_scan / 2,
        "str.format() should stop during the scan; full scan {full_scan:?}, timed scan {elapsed:?}"
    );
}

/// Fastest of several timings of `measure`: the `str.format()` timeout tests
/// compare millisecond-scale runs, and one run preempted by the parallel test
/// threads can lose a scheduler slice longer than the work being timed.
fn fastest_of_attempts(mut measure: impl FnMut() -> Duration) -> Duration {
    (0..5).map(|_| measure()).min().expect("at least one attempt")
}

#[test]
fn timeout_in_str_format_grouped_padding() {
    let tracker = ResourceTracker::new(ResourceLimits::default().max_feed_duration(Duration::from_millis(10)));
    let mut repl = MontyRepl::new("test.py", tracker, CompileOptions::default());
    let start = ThreadTime::now();
    let exc = repl
        .feed_run("'{:09223372036854775807,}'.format(1)", vec![], PrintWriter::Stdout)
        .expect_err("grouped padding must hit the time limit before allocating the full width");
    let elapsed = start.elapsed();

    assert_eq!(exc.exc_type(), ExcType::TimeoutError);
    assert!(
        elapsed < Duration::from_secs(2),
        "str.format() should terminate promptly, took {elapsed:?}"
    );
}

/// A str field above the large-result threshold is walked in polled steps, so a
/// deadline armed before the call fires inside the format rather than after it.
#[test]
fn timeout_in_str_format_large_str_field() {
    let mut repl = MontyRepl::new("test.py", ResourceTracker::default(), CompileOptions::default());
    repl.feed_run("s = 'x' * 20_000_000", vec![], PrintWriter::Stdout)
        .unwrap();

    repl.tracker_mut().set_max_feed_duration(Duration::from_millis(5));
    let start = ThreadTime::now();
    let exc = repl
        .feed_run("'{0:<1}'.format(s)", vec![], PrintWriter::Stdout)
        .expect_err("a large str field must observe the time limit");
    let elapsed = start.elapsed();

    assert_eq!(exc.exc_type(), ExcType::TimeoutError);
    assert!(
        elapsed < Duration::from_secs(2),
        "str.format() should stop inside the format, took {elapsed:?}"
    );
}

/// Test that `bytes.splitlines()` on large bytes respects the time limit.
///
/// `bytes_splitlines()` scans bytes for line endings and now checks the time limit.
#[test]
fn timeout_in_bytes_splitlines() {
    let code = r"
s = b'a\n' * 5_000_000
s.splitlines()
";
    assert_timeout_in_builtin(code, "bytes.splitlines()");
}

/// A single long line must poll even when no line break triggers a per-line check.
#[test]
fn timeout_in_bytes_splitlines_single_line() {
    let code = "data = b'a' * 131_072\nprint('start')\ndata.splitlines()\nprint('done')";
    let mut run = MontyRun::new(code.to_owned(), "test.py", vec![], CompileOptions::default()).unwrap();
    let budget = Duration::from_millis(50);
    let tracker = ResourceTracker::new(ResourceLimits::default().max_feed_duration(budget));
    let mut printed = CpuConsumingOutput {
        output: String::new(),
        burn: Some(budget * 2),
    };
    let exc = run
        .run(vec![], tracker, PrintWriter::Callback(&mut printed))
        .unwrap_err();
    assert_eq!(exc.exc_type(), ExcType::TimeoutError);
    // The final budget check would also raise, but only after printing "done".
    assert_eq!(printed.output, "start\n");
}

/// Test that `bytes.translate()` on large bytes respects the time limit even on the no-op path.
#[test]
fn timeout_in_bytes_translate() {
    let limits = ResourceLimits::default().max_feed_duration(Duration::from_millis(1));
    let (elapsed, result) = run_over_bytes("data.translate(None)", 64 * 1024 * 1024, limits);
    let exc = result.expect_err("expected the time limit to fire");
    assert_eq!(exc.exc_type(), ExcType::TimeoutError);
    assert!(
        elapsed < Duration::from_secs(2),
        "should terminate promptly, took {elapsed:?}"
    );
}

// === Timeout truncation in repr ===
// These tests verify that `repr()` on large containers respects the time limit
// and terminates promptly instead of hanging indefinitely. The repr methods
// (`repr_sequence_fmt`, `Dict::py_repr_fmt`, `SetInner::repr_fmt`) poll the
// limits every 64th item via `repr_should_truncate` and write `...[timeout]` when the
// time limit is exceeded, returning normally instead of propagating an error.
//
// Each test uses the external function "interrupt" pattern: the large object is
// built with NO time limit, then execution pauses at `interrupt()`. A short time
// limit is set before resuming, so only the `repr()` call is timed.

/// The execution clock measures *execution* time only: time spent suspended at
/// an external call must not consume the budget. Here the host stays away for
/// 3× the entire budget while the sandbox is suspended,
/// and execution still completes — under the old wall-clock-since-creation
/// accounting this raised TimeoutError on resume.
#[test]
fn suspension_time_does_not_count_toward_the_feed_budget() {
    let code = "interrupt()\nsum(range(100))";
    let run = MontyRun::new(code.to_owned(), "test.py", vec![], CompileOptions::default()).unwrap();
    let limits = ResourceLimits::default().max_feed_duration(Duration::from_millis(100));
    let progress = run
        .start(vec![], ResourceTracker::new(limits), PrintWriter::Stdout)
        .unwrap();
    let call = resolve_name_lookups(progress)
        .unwrap()
        .into_function_call()
        .expect("interrupt call");

    thread::sleep(Duration::from_millis(300));

    let progress = call.resume(MontyObject::none(), PrintWriter::Stdout).unwrap();
    let RunProgress::Complete(value) = progress else {
        panic!("expected Complete, got another suspension");
    };
    assert_eq!(value, MontyObject::int(4950));
}

/// `MontyRepl::call_function` is a host boundary like `feed_run`: it must
/// open an execution window so the execution clock advances
/// during the call. With the window left closed, `elapsed()` is frozen and an
/// infinite loop in the called function would run forever.
#[test]
fn call_function_enforces_the_feed_budget() {
    let limits = ResourceLimits::default().max_feed_duration(Duration::from_millis(50));
    let mut repl = MontyRepl::new("test.py", ResourceTracker::new(limits), CompileOptions::default());
    repl.feed_run(
        "def spin():\n    while True:\n        pass",
        vec![],
        PrintWriter::Stdout,
    )
    .unwrap();
    let exc = repl
        .call_function("spin", vec![], PrintWriter::Stdout)
        .expect_err("infinite loop must hit the time limit");
    assert_eq!(exc.exc_type(), ExcType::TimeoutError);
}

/// A native sort key doesn't dispatch bytecode. Use `sort` so no collection phase polls first.
#[test]
fn timeout_in_sort_key_loop() {
    let mut repl = MontyRepl::new("test.py", ResourceTracker::default(), CompileOptions::default());
    repl.feed_run("x = [0] * 4_000_000", vec![], PrintWriter::Stdout)
        .unwrap();
    repl.tracker_mut().set_max_feed_duration(Duration::from_millis(50));
    let start = ThreadTime::now();
    let exc = repl
        .feed_run("x.sort(key=int)", vec![], PrintWriter::Stdout)
        .expect_err("the key loop must hit the time limit");
    let elapsed = start.elapsed();
    assert_eq!(exc.exc_type(), ExcType::TimeoutError);
    // Polled, this stops one budget in at any machine speed; unpolled it runs
    // all 4M key calls before anything re-checks, which takes seconds.
    assert!(
        elapsed < Duration::from_millis(500),
        "should stop promptly, took {elapsed:?}"
    );
}

/// Many references to 16 long strings sharing a 1 MB prefix: each comparison scans the prefix, so the sort must
/// poll between comparisons rather than run Rust's uninterruptible `sort_by`.
#[test]
fn timeout_in_sort_of_long_strings() {
    let mut repl = MontyRepl::new("test.py", ResourceTracker::default(), CompileOptions::default());
    repl.feed_run(
        "s = 'a' * 1_000_000\nkeys = [s + chr(97 + i) for i in range(16)]\nx = [keys[i * 7 % 16] for i in range(20_000)]",
        vec![],
        PrintWriter::Stdout,
    )
    .unwrap();
    repl.tracker_mut().set_max_feed_duration(Duration::from_millis(50));
    let start = ThreadTime::now();
    let exc = repl
        .feed_run("x.sort()", vec![], PrintWriter::Stdout)
        .expect_err("the sort must hit the time limit");
    let elapsed = start.elapsed();
    assert_eq!(exc.exc_type(), ExcType::TimeoutError);
    assert!(
        elapsed < Duration::from_millis(500),
        "should stop promptly, took {elapsed:?}"
    );
}

/// `deepcopy` walks the whole graph inside a single call, reaching no dispatch
/// checkpoint, so its fill loops are all that bound it. The source is built in
/// an earlier feed, leaving only the copy to run against the limit.
#[test]
fn timeout_in_deepcopy_fill_loop() {
    let mut repl = MontyRepl::new("test.py", ResourceTracker::default(), CompileOptions::default());
    repl.feed_run("import copy\nx = [[0]] * 4_000_000", vec![], PrintWriter::Stdout)
        .unwrap();
    repl.tracker_mut().set_max_feed_duration(Duration::from_millis(50));
    let start = ThreadTime::now();
    let exc = repl
        .feed_run("copy.deepcopy(x)", vec![], PrintWriter::Stdout)
        .expect_err("the copy must hit the time limit");
    let elapsed = start.elapsed();
    assert_eq!(exc.exc_type(), ExcType::TimeoutError);
    // Polled, this stops one budget in at any machine speed; unpolled it walks
    // all 4M items before anything re-checks, which takes seconds.
    assert!(
        elapsed < Duration::from_millis(500),
        "should stop promptly, took {elapsed:?}"
    );
}

/// `copy.copy` reaches no dispatch checkpoint either, and its dict path has two
/// Rust loops to get past: the snapshot of every pair, then the re-hashing
/// fill. Both poll, so the copy stops a budget in whatever the dict costs per
/// entry — the claim the tests above make, and what makes a fixed threshold
/// safe here. Unpolled it copies all 4M entries first, which takes seconds.
///
/// Run at two budgets because the snapshot comes first: a short one stops
/// inside it and never reaches the fill, so only a budget past the snapshot
/// exercises the fill's own poll.
///
/// The passing time also includes releasing the snapshot after the limit
/// fires, which `memory-model-checks` makes slow enough to need more slack.
///
/// What this cannot see on its own is the snapshot's poll going missing: the
/// fill's would still stop the copy, a snapshot's worth of work later, which
/// is under the threshold at this size. That poll shows up instead in what
/// the passing time does — flat at a budget here, and proportional to the
/// dict without it, which is what made the earlier version of this test fail
/// under the coverage build.
#[test]
fn timeout_in_shallow_copy_fill_loop() {
    let mut repl = MontyRepl::new("test.py", ResourceTracker::default(), CompileOptions::default());
    repl.feed_run(
        "import copy\nx = {i: i for i in range(4_000_000)}",
        vec![],
        PrintWriter::Stdout,
    )
    .unwrap();

    // Well under the seconds an unpolled copy takes, so a missing poll
    // still fails even at the wider setting.
    let slack = if cfg!(feature = "memory-model-checks") {
        2000
    } else {
        500
    };
    for budget in [50, 600] {
        repl.tracker_mut().set_max_feed_duration(Duration::from_millis(budget));
        let start = ThreadTime::now();
        let exc = repl
            .feed_run("copy.copy(x)", vec![], PrintWriter::Stdout)
            .expect_err("the copy must hit the time limit");
        let elapsed = start.elapsed();
        assert_eq!(exc.exc_type(), ExcType::TimeoutError, "budget {budget}ms");
        assert!(
            elapsed < Duration::from_millis(budget + slack),
            "budget {budget}ms: should stop promptly, took {elapsed:?}"
        );
    }
}

/// Empty copies reserve no entry/index buffers, so their preflight must charge zero bytes.
#[test]
fn empty_container_copies_do_not_charge_entry_storage() {
    for code in [
        "len({}.copy())",
        "len(dict({}))",
        "from collections import Counter\nlen(Counter({}))",
        "from collections import defaultdict\nlen(defaultdict(None, {}))",
        "from collections import Counter\nc = Counter()\nc.update({})\nlen(c)",
        "s = set()\nlen(s.copy())",
        "s = set()\nlen(set(s))",
        "s = set()\nlen(frozenset(s))",
        "import copy\ns = set()\nlen(copy.copy(s))",
    ] {
        let mut run = MontyRun::new(code.to_owned(), "test.py", vec![], CompileOptions::default()).unwrap();
        // This binary has no allocator probe; a zero limit isolates bulk-allocation preflights.
        let tracker = ResourceTracker::new(ResourceLimits::default().max_memory(0));
        let result = run.run(vec![], tracker, PrintWriter::Stdout).unwrap();
        assert_eq!(result, MontyObject::int(0), "{code}");
    }
}

/// A direct dict copy polls while retaining entries and releases a partial copy on timeout.
#[test]
fn timeout_in_dict_copy_releases_partial_entries() {
    let mut repl = MontyRepl::new("test.py", ResourceTracker::default(), CompileOptions::default());
    repl.feed_run(
        "from collections import Counter\nshared = []\nd = {i: shared for i in range(4_000_000)}",
        vec![],
        PrintWriter::Stdout,
    )
    .unwrap();
    for code in ["d.copy()", "dict(d)", "Counter(d)"] {
        repl.tracker_mut().set_max_feed_duration(Duration::from_millis(50));
        let start = ThreadTime::now();
        let exc = repl
            .feed_run(code, vec![], PrintWriter::Stdout)
            .expect_err("the copy must hit the time limit");
        let elapsed = start.elapsed();
        assert_eq!(exc.exc_type(), ExcType::TimeoutError, "{code}");
        assert!(
            elapsed < Duration::from_secs(2),
            "{code}: should stop promptly, took {elapsed:?}"
        );
        // The next feed's GC scans the retained source under memory-model-checks.
        repl.tracker_mut().set_max_feed_duration(Duration::from_secs(5));
        assert_eq!(
            repl.feed_run("len(d)", vec![], PrintWriter::Stdout).unwrap(),
            MontyObject::int(4_000_000)
        );
    }
}

/// A refused copy must release the factory reference retained by its requested kind.
#[test]
#[cfg(feature = "ref-count-return")]
fn refused_dict_copy_releases_default_factory() {
    let mut repl = MontyRepl::new("test.py", ResourceTracker::default(), CompileOptions::default());
    repl.feed_run(
        "from collections import defaultdict\ndef make_factory():\n    captured = []\n    def factory():\n        return captured\n    return factory",
        vec![],
        PrintWriter::Disabled,
    ).unwrap();
    let initial_entries = repl.heap_entry_count();
    repl.feed_run(
        "factory = make_factory()\nsource = defaultdict(factory, {1: 2})",
        vec![],
        PrintWriter::Disabled,
    )
    .unwrap();
    // Without an allocator probe, zero isolates the nonempty table-copy preflight.
    repl.tracker_mut()
        .tighten_limits(&ResourceLimits::default().max_memory(0));
    let error = repl
        .feed_run("source.copy()", vec![], PrintWriter::Disabled)
        .expect_err("the table-copy preflight must reject the copy");
    assert_eq!(error.exc_type(), ExcType::MemoryError);
    repl.feed_run("source = None\nfactory = None", vec![], PrintWriter::Disabled)
        .unwrap();
    assert_eq!(
        repl.heap_entry_count(),
        initial_entries,
        "the rejected kind must not retain its factory"
    );
}

/// Shallow-copying an exception with attributes preflights allocation for the attribute table.
#[test]
fn memory_preflight_in_exception_shallow_copy() {
    let mut repl = MontyRepl::new("test.py", ResourceTracker::default(), CompileOptions::default());
    repl.feed_run(
        "import copy\nexc = ValueError('msg')\nexc.foo = 1\nexc.bar = 2",
        vec![],
        PrintWriter::Disabled,
    )
    .unwrap();
    repl.tracker_mut()
        .tighten_limits(&ResourceLimits::default().max_memory(0));
    let error = repl
        .feed_run("copy.copy(exc)", vec![], PrintWriter::Disabled)
        .expect_err("the table-copy preflight must reject the copy");
    assert_eq!(error.exc_type(), ExcType::MemoryError);
}

/// Full set copies must stop mid-fill and release every retained member on failure.
#[test]
#[cfg(feature = "ref-count-return")]
fn timeout_in_set_copy_releases_partial_entries() {
    let mut repl = MontyRepl::new("test.py", ResourceTracker::default(), CompileOptions::default());
    repl.feed_run("import copy\ntarget = set()", vec![], PrintWriter::Disabled)
        .unwrap();
    let initial_entries = repl.heap_entry_count();
    // Insert the heap-backed member first so a partial copy has retained it before timing out.
    repl.feed_run(
        "shared = ('a heap-backed set member',)\ns = {shared}\ns.update(range(4_000_000))",
        vec![],
        PrintWriter::Disabled,
    )
    .unwrap();
    for code in [
        "s.copy()",
        "copy.copy(s)",
        "set(s)",
        "frozenset(s)",
        "s | set()",
        "s.issubset(s)",
        "target |= s",
        "target.update(s)",
    ] {
        repl.tracker_mut().set_max_feed_duration(Duration::from_millis(50));
        let start = ThreadTime::now();
        let exc = repl
            .feed_run(code, vec![], PrintWriter::Disabled)
            .expect_err("the copy must hit the time limit");
        assert_eq!(exc.exc_type(), ExcType::TimeoutError, "{code}");
        assert!(
            start.elapsed() < Duration::from_secs(2),
            "{code}: copy did not stop promptly"
        );

        repl.tracker_mut().set_max_feed_duration(Duration::from_secs(5));
        assert_eq!(
            repl.feed_run("len(s)", vec![], PrintWriter::Disabled).unwrap(),
            MontyObject::int(4_000_001),
            "{code}"
        );
    }
    // In-place operations may retain a completed prefix when the budget expires.
    repl.feed_run("target.clear()\ns = None\nshared = None", vec![], PrintWriter::Disabled)
        .unwrap();
    assert_eq!(
        repl.heap_entry_count(),
        initial_entries,
        "partial copies must release their members"
    );
}

/// Pair snapshots must release retained values when the deadline expires before ordering begins.
#[test]
#[cfg(feature = "ref-count-return")]
fn timeout_in_counter_snapshot_releases_pairs() {
    let mut repl = MontyRepl::new("test.py", ResourceTracker::default(), CompileOptions::default());
    repl.feed_run("from collections import Counter", vec![], PrintWriter::Disabled)
        .unwrap();
    let initial_entries = repl.heap_entry_count();
    repl.feed_run(
        "shared = []\nsource = Counter(dict.fromkeys(range(1_000_000), shared))",
        vec![],
        PrintWriter::Disabled,
    )
    .unwrap();
    repl.tracker_mut().set_max_feed_duration(Duration::from_millis(10));
    let error = repl
        .feed_run("source.most_common()", vec![], PrintWriter::Disabled)
        .expect_err("snapshotting must hit the deadline");
    assert_eq!(error.exc_type(), ExcType::TimeoutError);
    repl.tracker_mut().set_max_feed_duration(Duration::from_secs(5));
    repl.feed_run("source = None\nshared = None", vec![], PrintWriter::Disabled)
        .unwrap();
    assert_eq!(
        repl.heap_entry_count(),
        initial_entries,
        "the partial snapshot must release its pairs"
    );
}

/// Feeds shorter than the dispatch-checkpoint interval never probe GC inside
/// the run loop, so only the host-boundary probe in `finish_host_turn` keeps
/// a stream of tiny cycle-making snippets from accumulating garbage (and from
/// tripping the boundary memory check on memory a collection would reclaim).
#[test]
#[cfg(feature = "ref-count-return")]
fn short_repl_feeds_still_collect_cycles() {
    let limits = ResourceLimits::default().gc_interval(1);
    let mut repl = MontyRepl::new("test.py", ResourceTracker::new(limits), CompileOptions::default());
    for _ in 0..20 {
        // Rebinding `c` orphans the previous iteration's cycle; each feed is
        // fewer instructions than the dispatch checkpoint interval.
        repl.feed_run("c = []", vec![], PrintWriter::Stdout).unwrap();
        repl.feed_run("c.append(c)", vec![], PrintWriter::Stdout).unwrap();
    }
    assert!(
        repl.heap_entry_count() <= 3,
        "boundary GC probe should collect orphaned cycles: {} live heap entries",
        repl.heap_entry_count()
    );
}

/// `call_function` applies the same host-boundary epilogue as `feed_run`: a
/// call whose over-budget repr truncates (swallowing the timeout) must still
/// fail rather than return the truncated value, and the discarded result's
/// refcounts are released (verified under `memory-model-checks`).
#[test]
fn call_function_rechecks_limits_at_exit() {
    let mut repl = MontyRepl::new("test.py", ResourceTracker::default(), CompileOptions::default());
    repl.feed_run(
        "x = ['abcdefghij'] * 100_000\ndef f():\n    return repr(x)",
        vec![],
        PrintWriter::Stdout,
    )
    .unwrap();
    // Arm a budget only for the call: repr of 100K strings blows it mid-format
    // and truncates, so only the exit re-check can surface the timeout.
    repl.tracker_mut().set_max_feed_duration(Duration::from_millis(10));
    let exc = repl
        .call_function("f", vec![], PrintWriter::Stdout)
        .expect_err("over-budget repr must fail the call even though it truncates");
    assert_eq!(exc.exc_type(), ExcType::TimeoutError);
}

/// The boundary limit check also covers turns ending in a Python exception:
/// session state survives exceptions, so an allocate-then-raise turn must
/// surface the uncatchable resource error, not its own exception, or repeated
/// short erroring feeds could evade the limits entirely.
#[test]
fn erroring_turns_still_hit_limits_at_exit() {
    let mut repl = MontyRepl::new("test.py", ResourceTracker::default(), CompileOptions::default());
    repl.feed_run(
        "x = ['abcdefghij'] * 100_000\ndef f():\n    s = repr(x)\n    raise ValueError(s[:3])",
        vec![],
        PrintWriter::Stdout,
    )
    .unwrap();
    // The over-budget repr truncates (swallowing the timeout), then the raise
    // ends the turn before any dispatch checkpoint can fire.
    repl.tracker_mut().set_max_feed_duration(Duration::from_millis(10));
    let exc = repl
        .call_function("f", vec![], PrintWriter::Stdout)
        .expect_err("the call must fail");
    assert_eq!(exc.exc_type(), ExcType::TimeoutError);
}

/// A caller-supplied generator state or NaN can make a rejection loop run forever.
#[test]
fn random_rejection_loops_observe_deadlines() {
    for expression in [
        "rng.normalvariate()",
        "rng.lognormvariate(0, 1)",
        "rng.gammavariate(2, 1)",
        "rng.gammavariate(float('nan'), 1)",
        "rng.betavariate(2, 3)",
        "rng.vonmisesvariate(0, float('nan'))",
        "rng.binomialvariate(5, 0.1)",
        "rng.binomialvariate(100, 0.5)",
        "rng.sample(range(100), 2)",
    ] {
        let code = format!(
            "import random\nrng = random.Random(0)\nrng.setstate((3, (0,) * 625, None))\ninterrupt()\n{expression}"
        );
        assert_timeout_promptly(&code, expression);
    }
}

/// Helper: runs `code` up to its `interrupt()` call without a time limit,
/// then resumes under a short one and asserts the rest raises `TimeoutError`
/// promptly — the native loop after `interrupt()` (a `repr()`, a union
/// construction) must poll the limit rather than run to completion.
fn assert_timeout_promptly(code: &str, label: &str) {
    let run = MontyRun::new(code.to_owned(), "test.py", vec![], CompileOptions::default()).unwrap();

    // Phase 1: build the large object with no time limit
    let limits = ResourceLimits::default();
    let progress = run
        .start(vec![], ResourceTracker::new(limits), PrintWriter::Stdout)
        .unwrap();
    let mut call = resolve_name_lookups(progress)
        .unwrap()
        .into_function_call()
        .expect("interrupt call");
    assert_eq!(call.function_name, "interrupt");

    // Phase 2: set a short time limit and resume — repr() should timeout
    call.tracker_mut().set_max_feed_duration(Duration::from_millis(10));

    let start = ThreadTime::now();
    let result = call.resume(MontyObject::none(), PrintWriter::Stdout);
    let elapsed = start.elapsed();

    let exc = result.unwrap_err();
    assert_eq!(
        exc.exc_type(),
        ExcType::TimeoutError,
        "{label}: expected TimeoutError, got: {exc}"
    );
    let msg = exc.message().unwrap();
    assert!(msg.starts_with("feed time limit exceeded:"));
    assert!(msg.ends_with("ms > 10ms"));
    assert!(
        elapsed < Duration::from_millis(200),
        "{label}: should terminate promptly, took {elapsed:?}"
    );
}

/// Test that `repr(large_list)` respects the time limit.
///
/// Uses a list of 100K short strings so that repr formatting is slow enough
/// to trigger the timeout.
#[test]
fn timeout_truncation_in_list_repr() {
    let code = r"
x = ['abcdefghij'] * 100_000
interrupt()
repr(x)
";
    assert_timeout_promptly(code, "list repr");
}

/// Test that `repr(large_dict)` respects the time limit.
///
/// Uses a dict with 100K entries where values are short strings,
/// making repr formatting slow enough to trigger the timeout.
#[test]
fn timeout_truncation_in_dict_repr() {
    let code = r"
x = {i: 'abcdefghij' for i in range(100_000)}
interrupt()
repr(x)
";
    assert_timeout_promptly(code, "dict repr");
}

/// Test that `repr()` of a widely bound `functools.partial` respects the time
/// limit.
///
/// The bound arguments and keywords are formatted in one native loop, so
/// without the shared `repr_should_truncate` counter the repr runs to completion
/// before any checkpoint — 500k arguments overshoot the deadline by more than
/// an order of magnitude over the bound asserted here.
#[test]
fn timeout_truncation_in_partial_repr() {
    let code = r"
import functools
def target(*args, **kwargs):
    return 0
p = functools.partial(target, *(['abcdefghij'] * 500_000))
interrupt()
repr(p)
";
    assert_timeout_promptly(code, "partial repr");
}

/// Test that `repr()` of a `types.GenericAlias` with many arguments respects
/// the time limit.
///
/// The arguments are formatted in one native loop, as a tuple's are, so the
/// same `repr_should_truncate` poll has to truncate it.
#[test]
fn timeout_truncation_in_generic_alias_repr() {
    let code = r"
alias = tuple[tuple(['abcdefghij'] * 500_000)]
interrupt()
repr(alias)
";
    assert_timeout_promptly(code, "generic alias repr");
}

/// Test that building a `typing.Union` from a huge tuple respects the time
/// limit.
///
/// Deduplication is a linear scan per member, so 200k distinct members would
/// run to completion in one native loop without the poll in
/// `Union::from_members`.
#[test]
fn timeout_in_union_construction() {
    let code = r"
import typing
members = tuple(range(200_000))
interrupt()
typing.Union[members]
";
    assert_timeout_promptly(code, "union construction");
}

/// Test that the match scans of `re.split()` and `re.findall()` respect the time limit.
///
/// Each scan collects its matches in one native loop, so a subject with a million
/// matches would run to completion without the poll in `check_slice_growth`. A
/// pattern with a capture group takes its own loop, `split_with_groups`.
#[test]
fn timeout_in_re_scans() {
    for expression in ["re.split('(,)', s)", "re.split(',', s)", "re.findall(',', s)"] {
        let code = format!("import re\ns = ',' * 1_000_000\ninterrupt()\n{expression}");
        assert_timeout_promptly(&code, expression);
    }
}

/// Test that `repr(large_set)` respects the time limit.
///
/// The elements are ints rather than strings so that the promptness bound
/// measures the timeout and not the teardown: freeing 300K distinct heap
/// strings after the truncated repr costs more than the whole time budget on
/// a loaded CI machine.
#[test]
fn timeout_truncation_in_set_repr() {
    let code = r"
x = {i for i in range(300_000)}
interrupt()
repr(x)
";
    assert_timeout_promptly(code, "set repr");
}

/// `re.finditer` releases the matches it already built when a later match hits the
/// backtracking limit.
#[test]
#[cfg(feature = "ref-count-return")]
fn re_finditer_error_releases_earlier_matches() {
    let code = r"
import re
try:
    re.finditer('a|(x+x+)+\\1y', 'aaa' + 'x' * 30 + 'zy')
    result = 'no error'
except re.PatternError:
    result = 'raised'
result
";
    let mut run = MontyRun::new(code.to_owned(), "test.py", vec![], CompileOptions::default()).expect("should parse");
    let output = run.run_ref_counts(vec![]).expect("should run");

    assert_eq!(output.value, MontyObject::string("raised".to_owned()));
    assert_eq!(output.unreachable, Vec::<String>::new());
}

/// Test that `re.sub` raises `re.PatternError` when the regex engine hits its backtracking limit.
///
/// The pattern `(x+x+)+\1y` forces `fancy_regex` into its backtracking VM (due to the
/// backreference `\1`). With enough `x`s followed by a non-matching character, the
/// exponential blowup exceeds the engine's backtracking step limit (~1M steps). The doubled
/// `x+` gets past fancy-regex 0.20's nested-repeat optimisation, which defuses `(a+)+`, and the
/// subject contains the `y` the pattern requires, so the engine's prefilter cannot skip it.
#[test]
fn re_sub_backtracking_limit_raises_pattern_error() {
    let code = r"
import re
re.sub('(x+x+)+\\1y', 'X', 'x' * 30 + 'zy')
";
    let mut ex = MontyRun::new(code.to_owned(), "test.py", vec![], CompileOptions::default()).unwrap();

    let result = ex.run_no_limits(vec![]);

    assert!(result.is_err(), "backtracking limit should raise an error");
    let exc = result.unwrap_err();
    assert_eq!(exc.exc_type(), ExcType::RePatternError);
    assert!(
        exc.message().is_some_and(|m| m.contains("backtrack")),
        "expected backtracking error, got: {exc}"
    );
}

/// Subroutine calls, a fancy-regex extension CPython lacks, are rejected before fancy-regex
/// compiles them, with CPython's error.
#[test]
fn re_subroutine_call_is_rejected_before_compiling() {
    let code = r"
import re
re.compile('(a\\g<1>?\\g<1>?\\g<1>?)')
";
    let mut ex = MontyRun::new(code.to_owned(), "test.py", vec![], CompileOptions::default()).unwrap();

    let start = Instant::now();
    let exc = ex.run_no_limits(vec![]).unwrap_err();

    assert!(
        start.elapsed() < Duration::from_secs(1),
        "rejection should be immediate"
    );
    assert_eq!(exc.exc_type(), ExcType::RePatternError);
    assert_eq!(exc.message(), Some("bad escape \\g at position 2"));
}

/// User slots that recurse through native dispatch must fail before exhausting the Rust stack.
#[test]
fn recursive_instance_protocols_are_bounded() {
    for (slot, body, invocation) in [
        ("__len__", "return len(self)", "len(obj)"),
        ("__len__", "return len(self)", "bool(obj)"),
        ("__bool__", "return bool(self)", "bool(obj)"),
        ("__neg__", "return -self", "-obj"),
        ("__add__", "return self + args[0]", "obj + ['argument']"),
        ("__radd__", "return args[0] + self", "['argument'] + obj"),
        (
            "__pow__",
            "return pow(self, *args)",
            "pow(obj, ['exponent'], ['modulus'])",
        ),
        ("__getitem__", "return self[args[0]]", "obj[['key']]"),
        ("__setitem__", "self[args[0]] = args[1]", "obj[['key']] = ['value']"),
        ("__call__", "return self(*args)", "obj(['argument'])"),
    ] {
        let code =
            format!("class Recursive:\n    def {slot}(self, *args):\n        {body}\nobj = Recursive()\n{invocation}");
        let mut runner = MontyRun::new(code, "test.py", vec![], CompileOptions::default()).unwrap();
        let error = runner
            .run_no_limits(vec![])
            .expect_err(&format!("slot {slot} should exceed the recursion limit"));
        assert_eq!(error.exc_type(), ExcType::RecursionError, "slot: {slot}");
    }

    // This cycle never pushes a Python frame: the slot is itself a callable instance.
    let code = "class Recursive:\n    pass\nobj = Recursive()\nRecursive.__call__ = obj\nobj(['argument'])";
    let mut runner = MontyRun::new(code.to_owned(), "test.py", vec![], CompileOptions::default()).unwrap();
    let error = runner.run_no_limits(vec![]).unwrap_err();
    assert_eq!(error.exc_type(), ExcType::RecursionError);
}

/// Source-driving `itertools` adaptors delegate `next()` to their wrapped
/// iterator on the native Rust stack, so attacker-controlled nesting depth
/// must be charged against the recursion limit — without the guard in
/// `ItertoolsIter::py_next`, deep nesting overflowed the stack and aborted
/// the process instead of raising a recoverable `RecursionError`.
#[test]
fn nested_itertools_adaptors_are_bounded_by_the_recursion_limit() {
    for wrap in [
        "itertools.islice(source, 0, None)",
        "itertools.chain(source)",
        "itertools.pairwise(source)",
        "itertools.compress(source, itertools.repeat(1))",
        "itertools.cycle(source)",
    ] {
        let code = format!(
            r"
import itertools
source = iter([1, 2, 3])
for _ in range(100):
    source = {wrap}
next(source)
"
        );
        let mut ex = MontyRun::new(code, "test.py", vec![], CompileOptions::default()).unwrap();

        let limits = ResourceLimits::default().max_recursion_depth(10);
        let result = ex.run(vec![], ResourceTracker::new(limits), PrintWriter::Stdout);

        let exc = result.expect_err("nested adaptors should exceed the recursion limit");
        assert_eq!(exc.exc_type(), ExcType::RecursionError, "wrapper: {wrap}");
    }
}

/// Companion to the test above: nesting *below* the limit still works — the
/// per-delegation recursion charge is transient (released as each `next()`
/// returns), so a legal nest must not accumulate depth across iterations.
#[test]
fn nested_itertools_adaptors_below_the_recursion_limit_iterate() {
    let code = r"
import itertools
source = iter([1, 2, 3])
for _ in range(150):
    source = itertools.islice(source, 0, None)
list(source)
";
    let mut ex = MontyRun::new(code.to_owned(), "test.py", vec![], CompileOptions::default()).unwrap();

    let limits = ResourceLimits::default().max_recursion_depth(200);
    let result = ex.run(vec![], ResourceTracker::new(limits), PrintWriter::Stdout);

    let list = result.expect("nesting below the recursion limit should succeed");
    assert_eq!(
        list,
        MontyObject::list([MontyObject::int(1), MontyObject::int(2), MontyObject::int(3)])
    );
}

/// Third companion: the level is owed by the delegation, so an adaptor that
/// answers from its own state must not cost one. `accumulate` yields its
/// `initial` without touching its source, so the same nest over it has to fit
/// in the same depth as one over a plain iterator — it needed one more while
/// `ItertoolsIter::py_next` charged before dispatching, and a spent `batched`
/// or a latched `takewhile` in that position was charged the same way.
#[test]
fn itertools_adaptors_charge_recursion_only_when_they_delegate() {
    // The shallowest limit that runs a fixed nest, found rather than pinned:
    // what matters is the difference between the two innermost iterators, not
    // the absolute depth the surrounding frames happen to use.
    // `yields` is the one item the innermost iterator produces, which differs
    // per adaptor — the combinatoric family yields tuples where the rest yield
    // whatever their source held.
    let min_depth = |inner: &str, yields: MontyObject| {
        let code = format!(
            r"
import itertools
source = {inner}
for _ in range(20):
    source = itertools.islice(source, 0, None)
next(source)
"
        );
        let mut ex = MontyRun::new(code, "test.py", vec![], CompileOptions::default()).unwrap();
        (1..=64)
            .find(|&depth| {
                let limits = ResourceLimits::default().max_recursion_depth(depth);
                match ex.run(vec![], ResourceTracker::new(limits), PrintWriter::Stdout) {
                    Ok(value) => {
                        assert_eq!(value, yields, "inner: {inner}");
                        true
                    }
                    Err(_) => false,
                }
            })
            .unwrap_or_else(|| panic!("no depth up to 64 ran the nest over {inner}"))
    };

    assert_eq!(
        min_depth("itertools.accumulate([], initial=1)", MontyObject::int(1)),
        min_depth("iter([1])", MontyObject::int(1)),
        "answering from adaptor state should cost no recursion level"
    );
    // The combinatoric family never delegates at all: the pool is collected at
    // construction, so every step is index arithmetic over values it owns.
    assert_eq!(
        min_depth("itertools.product([1])", MontyObject::tuple([MontyObject::int(1)])),
        min_depth("iter([(1,)])", MontyObject::tuple([MontyObject::int(1)])),
        "stepping a pool should cost no recursion level"
    );
}

/// Ordering deeply nested namedtuples must raise `RecursionError` in both tuple pairings.
#[test]
fn nested_namedtuple_ordering_is_bounded_by_the_recursion_limit() {
    for build in [
        "a = NT(0)\nb = NT(0)\nfor _ in range(100):\n    a = NT(a)\n    b = NT(b)",
        "a = NT(0)\nb = (0,)\nfor _ in range(100):\n    a = NT(a)\n    b = (b,)",
    ] {
        let code = format!(
            r"
from collections import namedtuple
NT = namedtuple('NT', ['x'])
{build}
a < b
"
        );
        let mut ex = MontyRun::new(code, "test.py", vec![], CompileOptions::default()).unwrap();

        let limits = ResourceLimits::default().max_recursion_depth(10);
        let result = ex.run(vec![], ResourceTracker::new(limits), PrintWriter::Stdout);

        let exc = result.expect_err("nested namedtuple ordering should exceed the recursion limit");
        assert_eq!(exc.exc_type(), ExcType::RecursionError, "build: {build}");
    }
}

/// Rich-comparison callbacks must charge re-entry before recursively invoking themselves.
#[test]
fn recursive_rich_comparisons_are_bounded() {
    for (method, op) in [
        ("__eq__", "=="),
        ("__ne__", "!="),
        ("__lt__", "<"),
        ("__le__", "<="),
        ("__gt__", ">"),
        ("__ge__", ">="),
    ] {
        let code = format!(
            "class Recursive:\n    def {method}(self, other):\n        return self {op} other\nRecursive() {op} Recursive()"
        );
        let mut run = MontyRun::new(code, "test.py", vec![], CompileOptions::default()).unwrap();
        let limits = ResourceLimits::default().max_recursion_depth(10);
        let exc = run
            .run(vec![], ResourceTracker::new(limits), PrintWriter::Stdout)
            .unwrap_err();
        assert_eq!(exc.exc_type(), ExcType::RecursionError, "operator {op}");
        allow_duplicates! {
            assert_snapshot!(exc.message().unwrap(), @"maximum recursion depth exceeded");
        }
    }
}

/// Comparison methods can recurse without pushing a Python frame.
#[test]
fn recursive_native_comparisons_are_bounded() {
    let code = r"
class Native:
    __lt__ = min
    __gt__ = min

x = Native()
items = [0, 1]
for _ in range(14):
    items = [items, x]
min(items)
";
    let mut run = MontyRun::new(code.to_owned(), "test.py", vec![], CompileOptions::default()).unwrap();
    let exc = run
        .run(vec![], ResourceTracker::default(), PrintWriter::Disabled)
        .unwrap_err();
    assert_eq!(exc.exc_type(), ExcType::RecursionError);
}

/// Every `itertools` adaptor whose `next` can loop natively without yielding.
///
/// Each pairs a discarding or draining adaptor with an infinite source.
/// `dropwhile` covers both native and Python predicates.
const ITERTOOLS_INFINITE_LOOPS: &[&str] = &[
    "next(itertools.dropwhile(bool, itertools.count(1)))",
    "def always(x):\n    return True\nnext(itertools.dropwhile(always, itertools.count(1)))",
    "next(itertools.filterfalse(bool, itertools.count(1)))",
    "next(itertools.compress(itertools.count(1), itertools.repeat(0)))",
    "next(itertools.islice(itertools.count(1), 10**18, None))",
    "next(itertools.starmap(max, itertools.repeat(itertools.count(1))))",
    "next(itertools.batched(itertools.count(1), 10**18))",
    // `groupby`'s skip loop: the key never changes, so the second `next` runs
    // over the source forever looking for the next group.
    "g = itertools.groupby(itertools.repeat(1))\nnext(g)\nnext(g)",
    // `chain.from_iterable` resolving empty sources, none of which yields.
    "next(itertools.chain.from_iterable(itertools.repeat([])))",
];

/// Test that adaptors discarding items from an infinite source still time out.
///
/// These loops sit inside one bytecode instruction and drive native sources, so
/// nothing returns to the dispatch checkpoint; each must poll the tracker
/// itself or the time limits are unenforceable.
#[test]
fn timeout_in_itertools_adaptor_loops() {
    for expr in ITERTOOLS_INFINITE_LOOPS {
        assert_timeout_in_builtin(&format!("import itertools\n{expr}"), expr);
    }
}

/// Native filtering must poll even when neither its source nor its predicate dispatches bytecode.
#[test]
fn timeout_in_native_filter_loops() {
    for source in [
        "import itertools\nlist(filter(None, itertools.repeat(0)))",
        "import itertools\nlist(filter(lambda x: False, itertools.count()))",
        "items = [0]\ndef reject(x):\n    items.append(x)\n    return False\nlist(filter(reject, items))",
        "next(filter(None, bytes(20_000_000)))",
    ] {
        assert_timeout_in_builtin(source, "native filter rejection loop");
    }
}

/// Ignoring Ascii85 bytes must not scan the full ignore list for each byte.
#[test]
fn a85decode_ignorechars_is_linear() {
    let code = "import base64\ndata = b'\\0' * 1000000\nignore = b'\\xff' * 1000000 + b'\\0'\nbase64.a85decode(data, ignorechars=ignore)";
    let mut ex = MontyRun::new(code.to_owned(), "test.py", vec![], CompileOptions::default()).unwrap();
    let limits = ResourceLimits::default().max_feed_duration(Duration::from_secs(2));
    let start = ThreadTime::now();
    let result = ex
        .run(vec![], ResourceTracker::new(limits), PrintWriter::Disabled)
        .unwrap();
    assert_eq!(result, MontyObject::bytes(vec![]));
    assert!(start.elapsed() < Duration::from_secs(2));
}

/// A refused unpacked call must release the kwargs it never passed on.
///
/// `f(*args, **kwargs)` owns the kwargs dict until the argument pack is built,
/// and building it became fallible when the `*args` clone gained its size
/// preflight. Dropping a `Value` does not decrement its refcount, so the kwargs
/// were stranded on the heap, which `memory-model-checks` turns into a panic.
/// The limit sits between the tuple's cost and the clone's estimate, so only
/// the clone is refused.
#[test]
fn a_refused_unpacked_call_releases_its_kwargs() {
    let code = "def f(*a, **k):\n    return len(a)\nt = tuple(range(10_000))\nf(*t, **{'a': [1, 2, 3]})";
    let mut ex = MontyRun::new(code.to_owned(), "test.py", vec![], CompileOptions::default()).unwrap();

    let limits = ResourceLimits::default().max_memory(10_000 * 16 + 8);
    let exc = ex
        .run(vec![], ResourceTracker::new(limits), PrintWriter::Stdout)
        .expect_err("the *args clone should be refused");
    assert_eq!(exc.exc_type(), ExcType::MemoryError);
}

/// A concatenation refused while cloning its right operand releases the clones of its left.
///
/// The right operand is built by appends, whose growth checks stay below the limit, so
/// only the 160 KB clone of it is refused; `memory-model-checks` panics on the stranded
/// `[]` clone if the left side leaks.
#[test]
fn a_refused_concatenation_releases_its_left_clones() {
    for (setup, kind) in [
        ("a = [[]]\nb = [None for _ in range(10_000)]", "list"),
        ("a = ([],)\nb = tuple(None for _ in range(10_000))", "tuple"),
        (
            "from collections import deque\na = deque([[]])\nb = deque(None for _ in range(10_000))",
            "deque",
        ),
    ] {
        let code = format!("{setup}\na + b");
        let mut ex = MontyRun::new(code, "test.py", vec![], CompileOptions::default()).unwrap();
        let limits = ResourceLimits::default().max_memory(150_000);
        let exc = ex
            .run(vec![], ResourceTracker::new(limits), PrintWriter::Stdout)
            .expect_err("cloning the right operand should be refused");
        assert_eq!(exc.exc_type(), ExcType::MemoryError, "{kind} + {kind}");
    }
}

#[test]
fn sequence_method_diagnostics_check_allocation() {
    let mut repl = MontyRepl::new("test.py", ResourceTracker::default(), CompileOptions::default());
    repl.feed_run(
        "cls = type('Example' + str(12345), (), {})\nobj = cls()",
        vec![],
        PrintWriter::Disabled,
    )
    .unwrap();

    for (expression, message) in [
        (
            "list.__mul__([], obj)",
            "'Example12345' object cannot be interpreted as an integer",
        ),
        (
            "list.__imul__([], obj)",
            "'Example12345' object cannot be interpreted as an integer",
        ),
        (
            "str.__rmul__('', obj)",
            "'Example12345' object cannot be interpreted as an integer",
        ),
        (
            "list.__add__([], obj)",
            r#"can only concatenate list (not "Example12345") to list"#,
        ),
        (
            "str.__add__('', obj)",
            r#"can only concatenate str (not "Example12345") to str"#,
        ),
        (
            "str.__contains__('', obj)",
            "'in <string>' requires string as left operand, not Example12345",
        ),
        (
            "obj in ''",
            "'in <string>' requires string as left operand, not Example12345",
        ),
        (
            "str.__format__('', obj)",
            "__format__() argument must be str, not Example12345",
        ),
    ] {
        *repl.tracker_mut() = ResourceTracker::new(ResourceLimits::default().max_memory(32));
        let error = repl.feed_run(expression, vec![], PrintWriter::Disabled).unwrap_err();
        assert_eq!(error.exc_type(), ExcType::MemoryError, "{expression}");

        *repl.tracker_mut() = ResourceTracker::default();
        let error = repl.feed_run(expression, vec![], PrintWriter::Disabled).unwrap_err();
        assert_eq!(error.exc_type(), ExcType::TypeError, "{expression}");
        assert_eq!(error.message(), Some(message));
    }
}

#[test]
fn native_repr_descriptor_checks_buffer_growth() {
    let mut repl = MontyRepl::new("test.py", ResourceTracker::default(), CompileOptions::default());
    repl.feed_run("items = [1, 2, 3]", vec![], PrintWriter::Disabled)
        .unwrap();

    *repl.tracker_mut() = ResourceTracker::new(ResourceLimits::default().max_memory(3));
    let error = repl
        .feed_run("items.__repr__()", vec![], PrintWriter::Disabled)
        .unwrap_err();
    assert_eq!(error.exc_type(), ExcType::MemoryError);

    *repl.tracker_mut() = ResourceTracker::default();
    assert_eq!(
        repl.feed_run("items.__repr__()", vec![], PrintWriter::Disabled)
            .unwrap(),
        MontyObject::string("[1, 2, 3]"),
    );
}

#[test]
fn literal_eval_budgets_the_decoded_length_of_adjacent_literals() {
    let padding = " ".repeat(64_000);
    for prefix in ["", "b"] {
        let code =
            format!("from ast import literal_eval\nliteral_eval(\"{prefix}'a'{padding}{prefix}'b'\") == {prefix}'ab'");
        let mut run = MontyRun::new(code, "test.py", vec![], CompileOptions::default()).unwrap();
        let limits = ResourceLimits::default().max_memory(32_000);
        let result = run
            .run(vec![], ResourceTracker::new(limits), PrintWriter::Disabled)
            .unwrap();
        assert_eq!(result, MontyObject::bool(true));
    }
}

/// `typing.assert_never` quotes at most 100 characters of the value's `repr`, and never builds the rest.
///
/// The list costs about 48 KB but its full `repr` is over 3 MB, so with a 300 KB limit the
/// error must stay an `AssertionError` with a short message, not a `MemoryError`.
#[test]
fn assert_never_caps_the_repr_it_builds() {
    let code = "from typing import assert_never\ns = 'x' * 1000\nassert_never([s] * 3000)";
    let mut ex = MontyRun::new(code.to_owned(), "test.py", vec![], CompileOptions::default()).unwrap();
    let limits = ResourceLimits::default().max_memory(300_000);
    let exc = ex
        .run(vec![], ResourceTracker::new(limits), PrintWriter::Stdout)
        .expect_err("assert_never always raises");
    assert_eq!(exc.exc_type(), ExcType::AssertionError);
    let expected = format!("Expected code to be unreachable, but got: ['{}...", "x".repeat(98));
    assert_eq!(exc.message(), Some(expected.as_str()));
}

#[test]
fn tuple_slices_check_the_selected_items_allocation() {
    let mut repl = MontyRepl::new("test.py", ResourceTracker::default(), CompileOptions::default());
    repl.feed_run(
        "from collections import namedtuple\nRecord = namedtuple('Record', ['f' + str(i) for i in range(32)])\nrecord = Record(*range(32))\nplain = tuple(record)",
        vec![],
        PrintWriter::Disabled,
    )
    .unwrap();

    *repl.tracker_mut() = ResourceTracker::new(ResourceLimits::default().max_memory(128));
    for name in ["plain", "record"] {
        for slice in ["[:]", "[::-1]"] {
            let expression = format!("{name}{slice}");
            let error = repl.feed_run(&expression, vec![], PrintWriter::Disabled).unwrap_err();
            assert_eq!(error.exc_type(), ExcType::MemoryError, "{expression}");
        }
        for (slice, expected) in [
            ("[1:12:3]", "(1, 4, 7, 10)"),
            ("[-2:1:-17]", "(30, 13)"),
            ("[2:4:-1]", "()"),
            ("[::2**100]", "(0,)"),
            ("[::-2**100]", "(31,)"),
        ] {
            let expression = format!("type({name}{slice}) is tuple and {name}{slice} == {expected}");
            assert_eq!(
                repl.feed_run(&expression, vec![], PrintWriter::Disabled).unwrap(),
                MontyObject::bool(true),
                "{expression}",
            );
        }
    }
}

#[test]
fn namedtuple_getnewargs_checks_only_the_backing_buffer() {
    let mut repl = MontyRepl::new("test.py", ResourceTracker::default(), CompileOptions::default());
    repl.feed_run(
        "from collections import namedtuple\nmarker = []\nshort = namedtuple('Short', 'item')(marker)\nwide = namedtuple('Wide', 'a b c d')(0, 1, 2, 3)",
        vec![],
        PrintWriter::Disabled,
    )
    .unwrap();

    *repl.tracker_mut() = ResourceTracker::new(ResourceLimits::default().max_memory(1));
    assert_eq!(
        repl.feed_run("short.__getnewargs__()[0] is marker", vec![], PrintWriter::Disabled)
            .unwrap(),
        MontyObject::bool(true),
    );
    let error = repl
        .feed_run("wide.__getnewargs__()", vec![], PrintWriter::Disabled)
        .unwrap_err();
    assert_eq!(error.exc_type(), ExcType::MemoryError);
}

#[test]
fn descriptor_hooks_check_the_pairs_and_queue_together() {
    let mut repl = MontyRepl::new("test.py", ResourceTracker::default(), CompileOptions::default());
    repl.feed_run(
        "p = property()\nns = {str(i): p for i in range(100)}\nsparse = dict.fromkeys(ns)\nsparse['0'] = p",
        vec![],
        PrintWriter::Disabled,
    )
    .unwrap();

    // The pair entries and the queue each fit separately.
    *repl.tracker_mut() = ResourceTracker::new(ResourceLimits::default().max_memory(10_000));
    repl.feed_run("C = type('C', (), sparse)", vec![], PrintWriter::Disabled)
        .unwrap();
    let error = repl
        .feed_run("C = type('C', (), ns)", vec![], PrintWriter::Disabled)
        .unwrap_err();
    assert_eq!(error.exc_type(), ExcType::MemoryError);
}

#[test]
fn namedtuple_concatenation_checks_combined_allocation() {
    let mut repl = MontyRepl::new("test.py", ResourceTracker::default(), CompileOptions::default());
    repl.feed_run(
        "from collections import namedtuple\nRecord = namedtuple('Record', ['f' + str(i) for i in range(32)])\nrecord = Record(*([None] * 31 + [[]]))\nplain = (None,) * 32",
        vec![],
        PrintWriter::Disabled,
    )
    .unwrap();

    // Either operand fits in 768 bytes, and the 64-item result requires 1,024.
    for expression in ["record + plain", "plain + record", "record + record"] {
        *repl.tracker_mut() = ResourceTracker::new(ResourceLimits::default().max_memory(768));
        let error = repl.feed_run(expression, vec![], PrintWriter::Disabled).unwrap_err();
        assert_eq!(error.exc_type(), ExcType::MemoryError, "{expression}");
    }

    *repl.tracker_mut() = ResourceTracker::default();
    assert_eq!(
        repl.feed_run(
            "len(record + plain) == 64 and (plain + record)[-1] is record[-1]",
            vec![],
            PrintWriter::Disabled,
        )
        .unwrap(),
        MontyObject::bool(true)
    );
}

/// Ordering a named tuple needs only the current pair, even for a large operand.
#[test]
fn namedtuple_ordering_does_not_allocate_operand_copies() {
    let mut repl = MontyRepl::new("test.py", ResourceTracker::default(), CompileOptions::default());
    repl.feed_run(
        "from collections import namedtuple\nLarge = namedtuple('Large', ['f' + str(i) for i in range(32)])\nSmall = namedtuple('Small', ['x'])\nlarge = Large([], *([None] * 31))\nsmall = Small([])\nlarge_tuple = tuple(large)\nsmall_tuple = ([],)",
        vec![],
        PrintWriter::Disabled,
    )
    .unwrap();

    *repl.tracker_mut() = ResourceTracker::new(ResourceLimits::default().max_memory(128));
    for expression in ["small < large", "small < large_tuple", "small_tuple < large"] {
        let result = repl.feed_run(expression, vec![], PrintWriter::Disabled).unwrap();
        assert_eq!(result, MontyObject::bool(true), "{expression}");
    }
}

// ---------------------------------------------------------------------------
// Per-feed and per-turn duration limits
// ---------------------------------------------------------------------------

/// Builds a REPL whose only time limit is a per-feed one.
fn feed_limited_repl(limit: Duration) -> MontyRepl {
    let limits = ResourceLimits::default().max_feed_duration(limit);
    MontyRepl::new("test.py", ResourceTracker::new(limits), CompileOptions::default())
}

/// The feed clock restarts at each feed, so a session may run indefinitely in
/// short snippets, each bounded on its own.
///
/// Each round spends the whole budget on purpose instead of timing a feed to
/// eat part of it: a feed clock only grows within its scope, so without the
/// reset the next feed would start already over budget. That is the same
/// assertion, off the wall clock.
#[test]
fn max_feed_duration_restarts_each_feed() {
    let mut repl = feed_limited_repl(Duration::from_millis(50));
    for _ in 0..3 {
        let exc = repl
            .feed_run("while True:\n    pass", vec![], PrintWriter::Stdout)
            .expect_err("the runaway feed must exhaust its budget");
        assert_eq!(exc.exc_type(), ExcType::TimeoutError);
        assert!(
            exc.message()
                .is_some_and(|m| m.starts_with("feed time limit exceeded:")),
            "the scope must be named, got {exc}"
        );
        assert_eq!(
            repl.feed_run("sum(range(1_000))", vec![], PrintWriter::Stdout)
                .expect("the next feed gets the whole budget back"),
            MontyObject::int(499_500)
        );
    }
}

/// The feed budget out-ranks the turn budget when a single check blows both,
/// because a new turn cannot recover from it.
#[test]
fn feed_limit_outranks_turn_limit() {
    let limits = ResourceLimits::default()
        .max_feed_duration(Duration::from_millis(50))
        .max_turn_duration(Duration::from_millis(50));
    let mut repl = MontyRepl::new("test.py", ResourceTracker::new(limits), CompileOptions::default());
    let exc = repl
        .feed_run("while True:\n    pass", vec![], PrintWriter::Stdout)
        .expect_err("both budgets are exceeded");
    assert!(
        exc.message()
            .is_some_and(|m| m.starts_with("feed time limit exceeded:")),
        "the feed limit should be reported, got {exc}"
    );
}

/// The turn clock restarts at each resume, so work split across host round
/// trips stays inside a per-turn budget that its total would blow.
///
/// The loop runs until the cumulative execution clock — the same clock the
/// turn budget reads — has passed several budgets' worth, which a cumulative
/// turn budget could not survive. A faster machine takes more turns to get there rather
/// than reaching the assertion on less work, so nothing here rides on
/// wall-clock speed.
#[test]
fn max_turn_duration_restarts_each_resume() {
    let budget = Duration::from_millis(50);
    // `interrupt` is resolved once, so the drive loop below is resumes only:
    // a repeated name lookup would restart the turn clock by itself.
    let code = "
pause = interrupt
total = 0
while True:
    total += sum(range(1_000))
    pause()
";
    let run = MontyRun::new(code.to_owned(), "test.py", vec![], CompileOptions::default()).unwrap();
    let limits = ResourceLimits::default().max_turn_duration(budget);
    let mut call = resolve_name_lookups(
        run.start(vec![], ResourceTracker::new(limits), PrintWriter::Stdout)
            .unwrap(),
    )
    .unwrap()
    .into_function_call()
    .expect("the first iteration suspends");
    while call.tracker().elapsed() < budget * 3 {
        call = call
            .resume(MontyObject::none(), PrintWriter::Stdout)
            .expect("the turn budget must not accumulate across resumes")
            .into_function_call()
            .expect("every iteration suspends");
    }
    // The sandbox loop never ends on its own, so close the run through the
    // host's teardown path: dropping a live suspension leaves the roots its
    // snapshot holds unreleased.
    call.abort(
        MontyException::new(ExcType::RuntimeError, Some("enough turns".to_owned())),
        PrintWriter::Stdout,
    )
    .unwrap_err();
}

/// A turn that runs away is caught even though the feed has no budget at all.
#[test]
fn max_turn_duration_is_enforced_alone() {
    let limits = ResourceLimits::default().max_turn_duration(Duration::from_millis(50));
    let mut repl = MontyRepl::new("test.py", ResourceTracker::new(limits), CompileOptions::default());
    let exc = repl
        .feed_run("while True:\n    pass", vec![], PrintWriter::Stdout)
        .expect_err("the runaway turn must be caught");
    assert_eq!(exc.exc_type(), ExcType::TimeoutError);
    assert!(
        exc.message()
            .is_some_and(|m| m.starts_with("turn time limit exceeded:")),
        "the scope must be named, got {exc}"
    );
}

/// An `n` too large to address raises `MemoryError` instead of aborting on the reservation.
#[test]
fn statistics_quantiles_unaddressable_n_is_a_memory_error() {
    let code = "import statistics\nstatistics.quantiles([1, 2], n=2**62)\n";
    let mut ex = MontyRun::new(code.to_owned(), "test.py", vec![], CompileOptions::default()).unwrap();
    let exc = ex
        .run_no_limits(vec![])
        .expect_err("an unaddressable result must be refused");
    assert_eq!(exc.exc_type(), ExcType::MemoryError);
}

/// `call_function` is its own unit of work: it opens a fresh feed, so a
/// session that has already spent one still gets the full per-feed budget.
///
/// The spent feed overruns rather than being timed to eat part of the budget,
/// so the test does not depend on wall-clock timing.
#[test]
fn call_function_starts_a_fresh_feed_budget() {
    let mut repl = feed_limited_repl(Duration::from_millis(50));
    repl.feed_run(
        "def work():\n    return sum(range(10_000))",
        vec![],
        PrintWriter::Stdout,
    )
    .unwrap();
    repl.feed_run("while True:\n    pass", vec![], PrintWriter::Stdout)
        .expect_err("the runaway feed must exhaust its budget");
    let value = repl
        .call_function("work", vec![], PrintWriter::Stdout)
        .expect("the call gets its own budget");
    assert_eq!(value, MontyObject::int(49_995_000));
}

/// Draining a large iterable into `bytes` checks allocation sizes and halts with MemoryError.
#[test]
fn bytes_iterable_respects_max_memory() {
    let mut ex = MontyRun::new(
        "import itertools\nbytes(itertools.repeat(0, 200_000))".to_owned(),
        "test.py",
        vec![],
        CompileOptions::default(),
    )
    .unwrap();
    let tracker = ResourceTracker::new(ResourceLimits::default().max_memory(10_000));
    let err = ex.run(vec![], tracker, PrintWriter::Stdout).unwrap_err();
    assert_eq!(err.exc_type(), ExcType::MemoryError);
}

/// Amplifying tabs with a large `tabsize` checks buffer growth and halts with MemoryError.
#[test]
fn bytes_expandtabs_respects_max_memory() {
    let mut ex = MontyRun::new(
        "b'\\t'.expandtabs(64 * 1024 * 1024)".to_owned(),
        "test.py",
        vec![],
        CompileOptions::default(),
    )
    .unwrap();
    let tracker = ResourceTracker::new(ResourceLimits::default().max_memory(10_000));
    let err = ex.run(vec![], tracker, PrintWriter::Stdout).unwrap_err();
    assert_eq!(err.exc_type(), ExcType::MemoryError);
}

/// Padding must report an allocation failure even when no memory limit is configured.
#[test]
fn bytes_padding_unaddressable_width_is_a_memory_error() {
    for source in ["b'x'", "bytearray(b'x')"] {
        for method in ["center", "ljust", "rjust", "zfill"] {
            let code = format!("{source}.{method}(2**62)");
            let mut ex = MontyRun::new(code.clone(), "test.py", vec![], CompileOptions::default()).unwrap();
            let exc = ex.run_no_limits(vec![]).unwrap_err();
            assert_eq!(exc.exc_type(), ExcType::MemoryError, "{code}");
        }
    }
}

/// An oversized `to_bytes` length raises `MemoryError` instead of aborting on allocation.
#[test]
fn to_bytes_unaddressable_length_is_a_memory_error() {
    let code = "(0).to_bytes(2**62)\n";
    let mut ex = MontyRun::new(code.to_owned(), "test.py", vec![], CompileOptions::default()).unwrap();
    let exc = ex
        .run_no_limits(vec![])
        .expect_err("an unaddressable result must be refused");
    assert_eq!(exc.exc_type(), ExcType::MemoryError);
}

/// Converting large bytes via `int.from_bytes` preflights scratch and digit storage and halts with MemoryError.
#[test]
fn from_bytes_respects_max_memory() {
    let code = "int.from_bytes(b'\\x01' * 200_000, 'big')";
    let mut ex = MontyRun::new(code.to_owned(), "test.py", vec![], CompileOptions::default()).unwrap();
    let tracker = ResourceTracker::new(ResourceLimits::default().max_memory(300_000));
    let err = ex.run(vec![], tracker, PrintWriter::Stdout).unwrap_err();
    assert_eq!(err.exc_type(), ExcType::MemoryError);
}

/// Converting large int via `int.to_bytes` respects max_memory without unbudgeted scratch allocations.
#[test]
fn to_bytes_respects_max_memory() {
    let code = "(1 << 2_000_000).to_bytes(300_000, 'big')\n";
    let mut ex = MontyRun::new(code.to_owned(), "test.py", vec![], CompileOptions::default()).unwrap();
    let tracker = ResourceTracker::new(ResourceLimits::default().max_memory(200_000));
    let err = ex.run(vec![], tracker, PrintWriter::Stdout).unwrap_err();
    assert_eq!(err.exc_type(), ExcType::MemoryError);
}

/// Large `int.to_bytes` and `bool.from_bytes` passes poll execution time budgets in chunks.
#[test]
fn timeout_in_to_bytes_and_bool_from_bytes() {
    let mut repl = MontyRepl::new("test.py", ResourceTracker::default(), CompileOptions::default());
    repl.feed_run(
        "big_neg = -(1 << 64)\nzero_buf = b'\\x00' * 200_000",
        vec![],
        PrintWriter::Stdout,
    )
    .expect("setup should succeed");

    for expr in [
        "big_neg.to_bytes(200_000, 'big', signed=True)",
        "(-1).to_bytes(200_000, 'big', signed=True)",
        "bool.from_bytes(zero_buf)",
    ] {
        repl.tracker_mut().set_max_feed_duration(Duration::from_nanos(1));
        let exc = repl
            .feed_run(expr, vec![], PrintWriter::Stdout)
            .expect_err("byte conversion loop must poll the time limit");
        assert_eq!(exc.exc_type(), ExcType::TimeoutError, "{expr}");
    }
}

#[test]
fn timeout_in_bytearray_native_scans() {
    for (setup, operation) in [
        ("a = b' ' * (4 * 1024 * 1024)", "bytearray.fromhex(a)"),
        ("a = bytearray(b'x' * (16 * 1024 * 1024))", "a.expandtabs()"),
        ("a = bytearray(b'\\t')", "a.expandtabs(64 * 1024 * 1024)"),
        ("a = bytearray(b'x' * (16 * 1024 * 1024))", "a.translate(None)"),
        ("a = bytearray(b'x' * (16 * 1024 * 1024))", "a.translate(None, a)"),
        ("a = bytearray(b'x' * (4 * 1024 * 1024))", "a.maketrans(a, a)"),
    ] {
        let mut repl = MontyRepl::new("test.py", ResourceTracker::default(), CompileOptions::default());
        repl.feed_run(setup, vec![], PrintWriter::Stdout).unwrap();
        // Windows thread CPU time can round a full translate(None) scan down to zero.
        // Measure the same wall clock as the feed deadline, taking the fastest run to limit scheduling noise.
        let full_scan = fastest_of_attempts(|| {
            let start = Instant::now();
            repl.feed_run(operation, vec![], PrintWriter::Stdout).unwrap();
            start.elapsed()
        });
        let elapsed = fastest_of_attempts(|| {
            repl.tracker_mut().set_max_feed_duration(full_scan / 10);
            let start = Instant::now();
            let exc = repl
                .feed_run(operation, vec![], PrintWriter::Stdout)
                .expect_err("the native byte loop must observe the time limit");
            assert_eq!(exc.exc_type(), ExcType::TimeoutError, "{operation}");
            start.elapsed()
        });
        assert!(
            elapsed < full_scan / 2,
            "{operation} must stop during native work: full {full_scan:?}, timed {elapsed:?}"
        );
    }
}
