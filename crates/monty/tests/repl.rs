//! Tests for stateful REPL execution with no replay.
//!
//! The REPL session keeps heap/global namespace state between snippets and executes
//! only the newly fed snippet each time.

use std::{fmt::Write, iter::once};

use insta::{allow_duplicates, assert_snapshot};
use monty::{
    DUMP_VERSION, Dump, DumpError, MIN_SUPPORTED_DUMP_VERSION, MontyRepl, ReplContinuationMode, ReplProgress,
    ReplStartError, Session, SessionRef, detect_repl_continuation_mode, dump,
};
use monty_types::{
    CallArgs, CompileOptions, ExcType, ExtFunctionResult, MontyException, MontyObject, MontyUuid, NameLookupResult,
    PrintWriter, ResourceLimits, ResourceTracker,
    unstable::{self, MontyNode},
};
use serde_json::to_value;

#[test]
fn repl_executes_only_new_code() {
    let mut repl = MontyRepl::new("repl.py", ResourceTracker::default(), CompileOptions::default());
    let init_output = feed_run_print(&mut repl, "counter = 0").unwrap();
    assert_eq!(init_output, MontyObject::none());

    // Execute a snippet that mutates state.
    let output = feed_run_print(&mut repl, "counter = counter + 1").unwrap();
    assert_eq!(output, MontyObject::none());

    // Feed only the read expression. If replay happened, we'd get 2 instead of 1.
    let output = feed_run_print(&mut repl, "counter").unwrap();
    assert_eq!(output, MontyObject::int(1));
}

#[test]
fn deletion_updates_existing_bindings_after_dump() {
    let (repl, _) =
        init_repl("items = [1, 2, 3]\nname = 'before'\ndef clear():\n    global name\n    del name, items[1:]");
    let mut repl = round_trip_repl(&repl);
    assert_eq!(feed_run_print(&mut repl, "clear()").unwrap(), MontyObject::none());
    let actual = feed_run_print(&mut repl, "('name' in locals(), items)").unwrap();
    assert_eq!(
        actual,
        MontyObject::tuple([MontyObject::bool(false), MontyObject::list([MontyObject::int(1)])])
    );
    assert_eq!(
        feed_run_print(&mut repl, "name = 42\nname").unwrap(),
        MontyObject::int(42)
    );
}

fn feed_run_print(repl: &mut MontyRepl, code: &str) -> Result<MontyObject, MontyException> {
    repl.feed_run(code, vec![], PrintWriter::Stdout)
}

fn init_repl(code: &str) -> (MontyRepl, MontyObject) {
    let mut repl = MontyRepl::new("repl.py", ResourceTracker::default(), CompileOptions::default());
    let output = feed_run_print(&mut repl, code).unwrap();
    (repl, output)
}

/// Round-trips an idle session through the dump format, asserting it comes back
/// on the same [`Session`] arm it went out on.
fn round_trip_repl(repl: &MontyRepl) -> MontyRepl {
    let bytes = dump("repl.py", None, &[], SessionRef::Idle(repl)).unwrap();
    match Dump::load(&bytes).unwrap().state {
        Session::Idle(repl) => *repl,
        _ => panic!("dumped an idle session, loaded something else"),
    }
}

/// Round-trips a suspended session through the dump format.
fn round_trip_progress(progress: &ReplProgress) -> ReplProgress {
    let bytes = dump("repl.py", None, &[], SessionRef::Suspended(progress)).unwrap();
    match Dump::load(&bytes).unwrap().state {
        Session::Suspended(progress) => *progress,
        _ => panic!("dumped a suspended session, loaded something else"),
    }
}

/// Only the `Display` string reaches a Python or JavaScript host — the worker
/// stringifies `DumpError` into a `RuntimeError` message at the boundary — so
/// every variant's wording is pinned here, including `Unsupported`, which has no
/// producer until a compatibility mechanism lands. Literal versions rather than
/// `DUMP_VERSION` keep the snapshots stable across a bump.
#[test]
fn dump_error_messages_are_stable() {
    assert_snapshot!(DumpError::NotADump.to_string(), @"not a monty dump");
    assert_snapshot!(
        DumpError::VersionTooOld {
            found: 7,
            min_supported: 9,
        }
        .to_string(),
        @"dump format version 7 is older than 9, the oldest this build reads"
    );
    assert_snapshot!(
        DumpError::VersionTooNew {
            found: 12,
            max_supported: 9,
        }
        .to_string(),
        @"dump format version 12 is newer than 9, the newest this build reads"
    );
    assert_snapshot!(
        DumpError::Unsupported {
            found: 7,
            reason: "`Heap` changed in version 9".to_string(),
        }
        .to_string(),
        @"dump format version 7 is unsupported: `Heap` changed in version 9"
    );
    // a header with nothing after it is the shortest payload failure
    let truncated = dump_repl("")[..8].to_vec();
    let err = Dump::load(&truncated).unwrap_err();
    assert!(matches!(err, DumpError::Payload(_)));
    assert_snapshot!(err.to_string(), @"malformed dump payload: end of input bytes");
}

/// The header must reject anything this build cannot read, and each rejection
/// must say which kind it was — a stale snapshot needs rebuilding, one from a
/// newer build needs a newer reader, a corrupt one needs investigating.
#[test]
fn dump_header_rejects_incompatible_data() {
    let repl = MontyRepl::new("repl.py", ResourceTracker::default(), CompileOptions::default());
    let bytes = dump("repl.py", None, &[], SessionRef::Idle(&repl)).unwrap();
    // pins the header layout (magic then little-endian version), not the version itself
    let mut expected_header = b"MONTY\0".to_vec();
    expected_header.extend_from_slice(&DUMP_VERSION.to_le_bytes());
    assert_eq!(&bytes[..8], expected_header.as_slice());

    // too short to even hold a header
    assert_eq!(Dump::load(&bytes[..3]).unwrap_err(), DumpError::NotADump);

    let mut wrong_magic = bytes.clone();
    wrong_magic[0] = b'X';
    assert_eq!(Dump::load(&wrong_magic).unwrap_err(), DumpError::NotADump);

    let previous_version = MIN_SUPPORTED_DUMP_VERSION - 1;
    let mut wrong_version = bytes.clone();
    wrong_version[6..8].copy_from_slice(&previous_version.to_le_bytes());
    assert_eq!(
        Dump::load(&wrong_version).unwrap_err(),
        DumpError::VersionTooOld {
            found: previous_version,
            min_supported: MIN_SUPPORTED_DUMP_VERSION
        }
    );

    // the other side of the range: intact bytes this build is simply too old for
    let next_version = DUMP_VERSION + 1;
    wrong_version[6..8].copy_from_slice(&next_version.to_le_bytes());
    assert_eq!(
        Dump::load(&wrong_version).unwrap_err(),
        DumpError::VersionTooNew {
            found: next_version,
            max_supported: DUMP_VERSION
        }
    );

    // trailing bytes are rejected rather than ignored, so a padded dump cannot
    // decode as the shorter valid one it starts with
    let mut trailing_data = bytes;
    trailing_data.push(0);
    let err = Dump::load(&trailing_data).unwrap_err();
    assert!(matches!(err, DumpError::Payload(_)));
    assert_snapshot!(err.to_string(), @"malformed dump payload: decode error: trailing bytes after the payload");
}

/// Transient GC colors cannot be restored: the collector's reader protection
/// relies on establishing Gray/White itself, even when the snapshot is invalid.
#[test]
fn dump_rejects_transient_gc_colors() {
    // A string built at runtime is a heap entry whose text appears nowhere else in
    // the dump; the entry's `color` field follows it. The heap must hold no
    // `Value::Ref`: rejected entries are dropped without `Heap::drop`'s cleanup,
    // which `memory-model-checks` reports as a refcount bug.
    const MARKER: &[u8] = b"gc-color-marker-12345";
    // `color` is serialized as key `C`, `Black` as `B`, `Gray`/`White` as `G`/`W`.
    const BLACK: &[u8] = b"\x61C\x61B";
    let bytes = dump_repl("s = 'gc-color-marker-' + str(12345)");
    let after_marker = offset_of(&bytes, MARKER) + MARKER.len();
    let color = after_marker + offset_of(&bytes[after_marker..], BLACK) + b"\x61C".len();
    assert!(Dump::load(&bytes).is_ok());

    let rejections: Vec<String> = [&b"\x61G"[..], b"\x61W"]
        .into_iter()
        .map(|transient| {
            let mut forged = bytes.clone();
            forged.splice(color..color + b"\x61B".len(), transient.iter().copied());
            let err = Dump::load(&forged).unwrap_err();
            assert!(matches!(err, DumpError::Payload(_)));
            err.to_string()
        })
        .collect();
    assert_snapshot!(rejections.join("\n"), @"
    malformed dump payload: decode error: snapshot contains a transient GC color
    malformed dump payload: decode error: snapshot contains a transient GC color
    ");
}

/// Dumps an idle session after running `code`.
fn dump_repl(code: &str) -> Vec<u8> {
    let (repl, _) = init_repl(code);
    dump("repl.py", None, &[], SessionRef::Idle(&repl)).unwrap()
}

/// The offset of the first occurrence of `marker` in `bytes`, so a forged dump
/// can be built by patching a known field rather than by rebuilding the payload.
fn offset_of(bytes: &[u8], marker: &[u8]) -> usize {
    bytes
        .windows(marker.len())
        .position(|window| window == marker)
        .expect("marker not found in dump")
}

#[test]
fn repl_persists_state_and_definitions() {
    let (mut repl, _) = init_repl("x = 10");

    feed_run_print(&mut repl, "def add(v):\n    return x + v").unwrap();
    feed_run_print(&mut repl, "x = 20").unwrap();
    let output = feed_run_print(&mut repl, "add(22)").unwrap();
    assert_eq!(output, MontyObject::int(42));
}

/// Names a star import binds are global slots later feeds compile against,
/// including a builtin it shadows (`math.pow`), and they survive a dump.
#[test]
fn repl_star_import_binds_names_for_later_feeds() {
    let (mut repl, _) = init_repl("def early():\n    return comb(4, 2)");
    feed_run_print(&mut repl, "from math import *").unwrap();
    assert_eq!(feed_run_print(&mut repl, "early()").unwrap(), MontyObject::int(6));
    assert_eq!(feed_run_print(&mut repl, "factorial(4)").unwrap(), MontyObject::int(24));
    assert_eq!(feed_run_print(&mut repl, "pow(2, 3)").unwrap(), MontyObject::float(8.0));
    let mut repl = round_trip_repl(&repl);
    assert_eq!(feed_run_print(&mut repl, "gcd(4, 6)").unwrap(), MontyObject::int(2));
}

/// `from __future__ import annotations` in one feed governs every later feed, as
/// in CPython's interactive mode, including after a dump round trip.
#[test]
fn repl_future_annotations_persist_across_feeds() {
    let (mut repl, _) = init_repl("from annotationlib import get_annotations");
    feed_run_print(&mut repl, "def before(x: 'Foo'): pass").unwrap();
    feed_run_print(&mut repl, "from __future__ import annotations").unwrap();
    let mut repl = round_trip_repl(&repl);
    feed_run_print(&mut repl, "def after(x: 'Foo'): pass").unwrap();
    let output = feed_run_print(&mut repl, "(get_annotations(before)['x'], get_annotations(after)['x'])").unwrap();
    assert_eq!(
        output,
        MontyObject::tuple([MontyObject::string("Foo"), MontyObject::string("'Foo'")])
    );

    // A host `call_function` of `exec` runs in a synthetic frame that carries the flag too.
    feed_run_print(&mut repl, "run = exec").unwrap();
    let source = MontyObject::string("def called(x: 'Foo'): pass");
    repl.call_function("run", vec![source], PrintWriter::Stdout).unwrap();
    let output = feed_run_print(&mut repl, "get_annotations(called)['x']").unwrap();
    assert_eq!(output, MontyObject::string("'Foo'"));
}

#[test]
fn repl_function_redefinition_uses_latest_definition() {
    let (mut repl, init_output) = init_repl("");
    assert_eq!(init_output, MontyObject::none());

    feed_run_print(&mut repl, "def f():\n    return 1").unwrap();
    assert_eq!(feed_run_print(&mut repl, "f()").unwrap(), MontyObject::int(1));

    feed_run_print(&mut repl, "def f():\n    return 2").unwrap();
    assert_eq!(feed_run_print(&mut repl, "f()").unwrap(), MontyObject::int(2));
}

#[test]
fn repl_nested_function_redefinition_updates_callers() {
    let (mut repl, init_output) = init_repl("");
    assert_eq!(init_output, MontyObject::none());

    feed_run_print(&mut repl, "def g():\n    return 10").unwrap();
    feed_run_print(&mut repl, "def f():\n    return g() + 1").unwrap();
    assert_eq!(feed_run_print(&mut repl, "f()").unwrap(), MontyObject::int(11));

    feed_run_print(&mut repl, "def g():\n    return 41").unwrap();
    assert_eq!(feed_run_print(&mut repl, "f()").unwrap(), MontyObject::int(42));
}

/// A later snippet's `def` for a builtin name must shadow that builtin for
/// future calls of an earlier-defined function that references the name.
#[test]
fn repl_function_late_binds_user_def_over_builtin() {
    let (mut repl, _) = init_repl("");
    feed_run_print(&mut repl, "def call_sum():\n    return sum([1, 2, 3])").unwrap();
    assert_eq!(
        feed_run_print(&mut repl, "call_sum()").unwrap(),
        MontyObject::int(6),
        "first call resolves via the builtin sum() fallback",
    );

    feed_run_print(&mut repl, "def sum(*args):\n    return 42").unwrap();
    assert_eq!(
        feed_run_print(&mut repl, "call_sum()").unwrap(),
        MontyObject::int(42),
        "after `def sum`, the previously-compiled call_sum picks up the new module binding",
    );
}

/// Similar to `repl_function_late_binds_user_def_over_builtin`, but for
/// global variables directly.
#[test]
fn repl_module_scope_binds_user_def_over_builtin() {
    let (mut repl, _) = init_repl("");
    assert_eq!(
        feed_run_print(&mut repl, "max(1, 2)").unwrap(),
        MontyObject::int(2),
        "snippet 1: builtin max wins because nothing else is bound",
    );

    feed_run_print(&mut repl, "def max(*args):\n    return 'shadowed'").unwrap();
    assert_eq!(
        feed_run_print(&mut repl, "max(1, 2)").unwrap(),
        MontyObject::string("shadowed".to_owned()),
        "snippet 3: module-level call sees the user-defined max bound in snippet 2",
    );
}

#[test]
fn repl_runtime_error_keeps_partial_state_consistent() {
    let (mut repl, init_output) = init_repl("");
    assert_eq!(init_output, MontyObject::none());

    let result = feed_run_print(&mut repl, "def f():\n    return 41\nx = 1\nraise RuntimeError('boom')");
    assert!(result.is_err(), "snippet should raise RuntimeError");

    // Definitions and assignments that happened before the exception should remain valid.
    assert_eq!(feed_run_print(&mut repl, "f()").unwrap(), MontyObject::int(41));
    assert_eq!(feed_run_print(&mut repl, "x").unwrap(), MontyObject::int(1));
}

#[test]
fn repl_heap_mutations_are_not_replayed() {
    let (mut repl, _) = init_repl("items = []");

    feed_run_print(&mut repl, "items.append(1)").unwrap();
    assert_eq!(
        feed_run_print(&mut repl, "items").unwrap(),
        MontyObject::list([MontyObject::int(1)])
    );

    feed_run_print(&mut repl, "items.append(2)").unwrap();
    assert_eq!(
        feed_run_print(&mut repl, "items").unwrap(),
        MontyObject::list([MontyObject::int(1), MontyObject::int(2)])
    );
}

#[test]
fn repl_detects_continuation_mode_for_common_cases() {
    assert_eq!(
        detect_repl_continuation_mode("value = 1\n"),
        ReplContinuationMode::Complete
    );
    assert_eq!(
        detect_repl_continuation_mode("if True:\n"),
        ReplContinuationMode::IncompleteBlock
    );
    assert_eq!(
        detect_repl_continuation_mode("[1,\n"),
        ReplContinuationMode::IncompleteImplicit
    );
    for source in [
        "value = '''first line\n",
        "value = \"\"\"first line\n",
        "value = r\"\"\"first line\n",
        "value = b\"\"\"first line\n",
        "value = f\"\"\"first line\n",
        "value = t\"\"\"first line\n",
    ] {
        assert_eq!(
            detect_repl_continuation_mode(source),
            ReplContinuationMode::IncompleteImplicit,
            "source: {source:?}",
        );
    }
    for source in ["value = 'first line\n", "value = \"first line\n"] {
        assert_eq!(
            detect_repl_continuation_mode(source),
            ReplContinuationMode::Complete,
            "source: {source:?}",
        );
    }
    assert_eq!(
        detect_repl_continuation_mode("value = \"\"\"first line\nsecond line\"\"\"\n"),
        ReplContinuationMode::Complete
    );
    assert_eq!(
        detect_repl_continuation_mode("@decorator\n"),
        ReplContinuationMode::IncompleteImplicit
    );
    assert_eq!(
        detect_repl_continuation_mode("@first\n@second\n"),
        ReplContinuationMode::IncompleteImplicit
    );
    assert_eq!(
        detect_repl_continuation_mode("@decorator\nvalue = 1"),
        ReplContinuationMode::Complete
    );
    assert_eq!(
        detect_repl_continuation_mode("@decorator\nvalue = 1\n"),
        ReplContinuationMode::Complete
    );
    assert_eq!(
        detect_repl_continuation_mode("@decorator\nclass SearchResult:\n"),
        ReplContinuationMode::IncompleteBlock
    );
    assert_eq!(
        detect_repl_continuation_mode("@decorator\ndef search():\n"),
        ReplContinuationMode::IncompleteBlock
    );
    assert_eq!(
        detect_repl_continuation_mode("@decorator\nasync def search():\n"),
        ReplContinuationMode::IncompleteBlock
    );
    assert_eq!(detect_repl_continuation_mode("@\n"), ReplContinuationMode::Complete);
}

#[test]
fn repl_tracebacks_use_incrementing_python_input_filenames() {
    let (mut repl, init_output) = init_repl("");
    assert_eq!(init_output, MontyObject::none());

    let first = feed_run_print(&mut repl, "missing_name").unwrap_err();
    let second = feed_run_print(&mut repl, "missing_name").unwrap_err();

    assert_eq!(first.traceback().len(), 1);
    assert_eq!(second.traceback().len(), 1);
    assert_eq!(first.traceback()[0].filename, "<python-input-0>");
    assert_eq!(second.traceback()[0].filename, "<python-input-1>");
}

#[test]
fn repl_cross_snippet_traceback_resolves_against_defining_source() {
    // Tracebacks for a function defined in snippet 0 and called in snippet 1
    // must resolve frame positions against the source of the snippet that
    // actually produced the `CodeRange`, not the source of the snippet that
    // triggered the exception. `CodeRange` stores raw byte offsets, so
    // indexing snippet 0's offsets into snippet 1's source would give wrong
    // line/column/preview-line data (or worse).
    let (mut repl, _) = init_repl("");

    feed_run_print(&mut repl, "def f():\n    raise ValueError('boom')").unwrap();
    let err = feed_run_print(&mut repl, "f()").unwrap_err();

    let tb = err.traceback();
    assert_eq!(tb.len(), 2, "expected call-site + raise-site frames");

    // Frame 0: the call site, snippet 1.
    assert_eq!(tb[0].filename, "<python-input-1>");
    assert_eq!(tb[0].start.line, 1);
    assert_eq!(tb[0].preview_line.as_deref(), Some("f()"));

    // Frame 1: the raise inside f(), defined in snippet 0.
    assert_eq!(tb[1].filename, "<python-input-0>");
    assert_eq!(tb[1].start.line, 2);
    assert_eq!(
        tb[1].preview_line.as_deref(),
        Some("    raise ValueError('boom')"),
        "preview line must come from the snippet that defined f, not the current snippet"
    );
}

#[test]
fn repl_dump_load_survives_between_snippets() {
    let (mut repl, _) = init_repl("total = 1");
    feed_run_print(&mut repl, "total = total + 1").unwrap();

    let mut loaded = round_trip_repl(&repl);

    feed_run_print(&mut loaded, "total = total * 21").unwrap();
    let output = feed_run_print(&mut loaded, "total").unwrap();
    assert_eq!(output, MontyObject::int(42));
}

/// The current `decimal` context is session state: a `prec` set in one feed governs
/// the next, survives a failing feed, and survives a dump round-trip.
#[test]
fn repl_decimal_context_persists_across_feeds_and_dumps() {
    let (mut repl, _) = init_repl("import decimal\ndecimal.getcontext().prec = 5");
    let output = feed_run_print(&mut repl, "decimal.getcontext().prec").unwrap();
    assert_eq!(output, MontyObject::int(5));

    feed_run_print(&mut repl, "decimal.getcontext().prec = 7\n1 / 0").unwrap_err();
    let output = feed_run_print(&mut repl, "import decimal\ndecimal.getcontext().prec").unwrap();
    assert_eq!(output, MontyObject::int(7));

    let mut loaded = round_trip_repl(&repl);
    let output = feed_run_print(&mut loaded, "decimal.getcontext().prec").unwrap();
    assert_eq!(output, MontyObject::int(7));
}

#[test]
fn repl_dump_load_derives_exact_positional_call_plans() {
    let (repl, _) = init_repl("def add(a, b):\n    return a + b\n\nasync def async_add(a, b):\n    return a + b");
    let mut loaded = round_trip_repl(&repl);

    assert_eq!(
        feed_run_print(&mut loaded, "add(20, 22)").unwrap(),
        MontyObject::int(42)
    );
    assert_eq!(
        feed_run_print(&mut loaded, "await async_add(20, 22)").unwrap(),
        MontyObject::int(42)
    );

    // The fast path's arg-count guard must also survive the round trip: a
    // mismatched call has to fall back to the general binder (and its error),
    // not silently misfire the cached plan.
    let err = feed_run_print(&mut loaded, "add(1)").unwrap_err();
    assert_eq!(err.message(), Some("add() missing 1 required positional argument: 'b'"));
}

/// Default arguments, variadics and nested closure slots survive restoration.
#[test]
fn repl_dump_load_preserves_function_metadata() {
    let (repl, _) = init_repl(
        r"
def outer(pos=10, /, arg=20, *, kw=12):
    def middle(*args, **kwargs):
        local = 1
        def inner():
            return pos + arg + kw + local, args, kwargs
        return inner
    return middle
saved = outer()(99, tag='saved')
",
    );
    let mut loaded = round_trip_repl(&repl);
    feed_run_print(
        &mut loaded,
        r"
assert saved() == (43, (99,), {'tag': 'saved'})
assert outer(1, arg=2, kw=3)(4, extra=5)() == (7, (4,), {'extra': 5})
",
    )
    .unwrap();
}

#[test]
fn repl_dump_load_preserves_heap_aliasing() {
    let (mut repl, _) = init_repl("a = []\nb = a");

    feed_run_print(&mut repl, "a.append(1)").unwrap();

    let mut loaded = round_trip_repl(&repl);

    feed_run_print(&mut loaded, "b.append(2)").unwrap();
    assert_eq!(
        feed_run_print(&mut loaded, "a").unwrap(),
        MontyObject::list([MontyObject::int(1), MontyObject::int(2)])
    );
    assert_eq!(
        feed_run_print(&mut loaded, "b").unwrap(),
        MontyObject::list([MontyObject::int(1), MontyObject::int(2)])
    );
}

#[test]
fn repl_start_external_call_resumes_to_updated_repl() {
    let (repl, init_output) = init_repl("");
    assert_eq!(init_output, MontyObject::none());

    // With LoadGlobalCallable, function calls go directly to FunctionCall
    let progress = repl.feed_start("ext_fn(41) + 1", vec![], PrintWriter::Stdout).unwrap();
    let call = progress.into_function_call().expect("expected function call");
    assert_eq!(call.function_name, "ext_fn");
    assert_eq!(call.args.args().collect::<Vec<_>>(), vec![MontyObject::int(41)]);

    let progress = call.resume(MontyObject::int(41), PrintWriter::Stdout).unwrap();
    let (mut repl, value) = progress.into_complete().expect("expected completion");
    assert_eq!(value, MontyObject::int(42));
    assert_eq!(feed_run_print(&mut repl, "x = 5").unwrap(), MontyObject::none());
    assert_eq!(feed_run_print(&mut repl, "x").unwrap(), MontyObject::int(5));
}

#[test]
fn repl_feed_start_restores_comprehension_slots_before_next_turn() {
    let (repl, _) = init_repl("");

    let progress = repl
        .feed_start(
            "items = [i for i in [1]]\nitems = [i for i in [2]]\n",
            vec![],
            PrintWriter::Stdout,
        )
        .unwrap();
    let (repl, value) = progress.into_complete().expect("expected completion");
    assert_eq!(value, MontyObject::none());

    let progress = repl.feed_start("foo()", vec![], PrintWriter::Stdout).unwrap();
    let call = progress.into_function_call().expect("expected function call");
    assert_eq!(call.function_name, "foo");
    assert_eq!(call.args.args().len(), 0);
    let _repl = call.into_repl();
}

#[test]
fn repl_feed_start_restores_comprehension_slots_after_runtime_error() {
    let (repl, _) = init_repl("");

    let err = repl
        .feed_start("items = [1 / i for i in [0]]", vec![], PrintWriter::Stdout)
        .expect_err("expected runtime error");

    let progress = err.repl.feed_start("foo()", vec![], PrintWriter::Stdout).unwrap();
    let call = progress.into_function_call().expect("expected function call");
    assert_eq!(call.function_name, "foo");
    assert_eq!(call.args.args().len(), 0);
    let _repl = call.into_repl();
}

/// A snippet that rebinds existing globals to a fresh literal and function
/// before suspending, then gets abandoned, must leave those globals usable:
/// the ids they now hold were appended by the abandoned snippet.
#[test]
fn repl_abandoned_snippet_keeps_rebound_globals_usable() {
    const REBIND: &str = "x = 'rebound literal'\ndef f():\n    return 2\next_fn()";
    let check = |mut repl: MontyRepl| {
        assert_eq!(
            feed_run_print(&mut repl, "x").unwrap(),
            MontyObject::string("rebound literal".to_owned())
        );
        assert_eq!(feed_run_print(&mut repl, "f()").unwrap(), MontyObject::int(2));
        // A new definition must not collide with the abandoned snippet's ids.
        feed_run_print(&mut repl, "def g():\n    return f() + 1").unwrap();
        assert_eq!(feed_run_print(&mut repl, "g()").unwrap(), MontyObject::int(3));
    };

    let (repl, _) = init_repl("x = 'old'\ndef f():\n    return 1");
    let progress = repl.feed_start(REBIND, vec![], PrintWriter::Stdout).unwrap();
    check(
        progress
            .into_function_call()
            .expect("expected function call")
            .into_repl(),
    );

    let (repl, _) = init_repl("x = 'old'\ndef f():\n    return 1");
    let progress = repl.feed_start(REBIND, vec![], PrintWriter::Stdout).unwrap();
    check(round_trip_progress(&progress).into_repl());

    let (repl, _) = init_repl("x = 'old'\ndef f():\n    return 1\nasync def main():\n    await ext_fn()");
    let progress = repl
        .feed_start(
            "x = 'rebound literal'\ndef f():\n    return 2\nawait main()",
            vec![],
            PrintWriter::Stdout,
        )
        .unwrap();
    let call = progress.into_function_call().expect("expected function call");
    let progress = call.resume_pending(PrintWriter::Stdout).unwrap();
    check(
        progress
            .into_resolve_futures()
            .expect("expected resolve futures")
            .into_repl(),
    );
}

/// Snippets that fail before running (syntax error, compile error, invalid
/// input) leave the session's earlier definitions callable and later
/// definitions working — compilation retains the session's tables.
#[test]
fn repl_failed_snippets_keep_session_tables() {
    let (mut repl, _) = init_repl("def f():\n    return 1");

    let err = feed_run_print(&mut repl, "def g(:").unwrap_err();
    assert_eq!(err.exc_type(), ExcType::SyntaxError);
    assert_eq!(feed_run_print(&mut repl, "f()").unwrap(), MontyObject::int(1));

    let err = feed_run_print(&mut repl, "__name__ = 'x'").unwrap_err();
    assert_eq!(err.exc_type(), ExcType::NotImplementedError);
    assert_eq!(feed_run_print(&mut repl, "f()").unwrap(), MontyObject::int(1));

    let err = repl
        .feed_run(
            "bad",
            vec![("bad".to_owned(), MontyObject::repr("bad".to_owned()))],
            PrintWriter::Stdout,
        )
        .unwrap_err();
    assert_eq!(
        err.message(),
        Some("invalid input type: 'Repr' is not a valid input value")
    );
    assert_eq!(feed_run_print(&mut repl, "f()").unwrap(), MontyObject::int(1));

    feed_run_print(&mut repl, "def h():\n    return f() + 1").unwrap();
    assert_eq!(feed_run_print(&mut repl, "h()").unwrap(), MontyObject::int(2));

    let err = repl
        .feed_start("def g(:", vec![], PrintWriter::Stdout)
        .expect_err("expected syntax error");
    assert_eq!(err.error.exc_type(), ExcType::SyntaxError);
    let mut repl = err.repl;
    assert_eq!(feed_run_print(&mut repl, "h()").unwrap(), MontyObject::int(2));
}

/// Rejection at any compiler stage leaves all committed tables unchanged.
#[test]
fn repl_rejected_compilation_keeps_no_products() {
    let (mut repl, _) = init_repl("def existing():\n    return 'retained'");
    let before = to_value(&repl).unwrap();
    let mut errors = Vec::new();
    for code in [
        "def broken(:",
        "def pending():\n    nonlocal absent",
        "def pending():\n    return ('uncommitted', b'uncommitted', 123456789012345678901234567890)\n__name__ = 'rejected'",
    ] {
        errors.push(feed_run_print(&mut repl, code).unwrap_err().to_string());
        let after = to_value(&repl).unwrap();
        assert_eq!(after["interns"], before["interns"]);
        assert_eq!(after["global_names"], before["global_names"]);
    }
    assert_snapshot!("rejected_compilation_errors", errors.join("\n\n"));
    let mut repl = round_trip_repl(&repl);
    assert_eq!(
        feed_run_print(&mut repl, "existing()").unwrap(),
        MontyObject::string("retained".to_owned())
    );
    feed_run_print(&mut repl, "exec('def accepted():\\n    return 42')").unwrap();
    let mut repl = round_trip_repl(&repl);
    assert_eq!(feed_run_print(&mut repl, "accepted()").unwrap(), MontyObject::int(42));
}

/// Static tags, owned strings and reserved IDs stay canonical across feeds and snapshots.
#[test]
fn repl_interns_deduplicate_static_and_owned_strings() {
    let source = "def keepends(custom_parameter='owned-name'):\n    return (custom_parameter.splitlines(keepends=False)[0], 'keepends', 'κ', 'x', '')\nkeepends(custom_parameter='owned-name')";
    let runtime_source = format!("exec({source:?})\nkeepends()");
    let (mut repl, _) = init_repl("");
    let expected =
        MontyObject::tuple(["owned-name", "keepends", "κ", "x", ""].map(|text| MontyObject::string(text.to_owned())));

    for code in [source, source, &runtime_source] {
        assert_eq!(feed_run_print(&mut repl, code).unwrap(), expected);
        let state = to_value(&repl).unwrap();
        let strings = state["interns"]["strings"].as_array().unwrap();
        for text in ["keepends", "custom_parameter", "owned-name", "κ"] {
            assert_eq!(strings.iter().filter(|value| value.as_str() == Some(text)).count(), 1);
        }
        for text in ["", "x"] {
            assert_eq!(strings.iter().filter(|value| value.as_str() == Some(text)).count(), 0);
        }
        repl = round_trip_repl(&repl);
        assert_eq!(feed_run_print(&mut repl, "keepends()").unwrap(), expected);
    }
}

/// Frame admission must reject runtime compilation before publishing any code or names.
#[test]
fn repl_rejected_snippet_admission_keeps_no_products() {
    for (builtin, source) in [
        (
            "exec",
            "def pending():\n    return ('uncommitted', b'uncommitted')\nglobal newly_bound\nnewly_bound = pending",
        ),
        (
            "eval",
            "lambda: ('uncommitted', b'uncommitted', 123456789012345678901234567890)",
        ),
    ] {
        for namespace in ["", ", ns"] {
            let (mut repl, _) = init_repl(&format!(
                "ns = {{}}\nsource = {source:?}\ndef attempt():\n    try:\n        {builtin}(source{namespace})\n    except RecursionError as exc:\n        return str(exc)"
            ));
            *repl.tracker_mut() = ResourceTracker::new(ResourceLimits::default().max_recursion_depth(1));

            // Warm the host-call wrapper's argument slot before comparing tables.
            let result = repl.call_function("attempt", vec![], PrintWriter::Stdout).unwrap();
            assert_eq!(
                result,
                MontyObject::string("maximum recursion depth exceeded".to_owned())
            );
            let mut expected = to_value(&repl).unwrap();
            for snippet in 2..5 {
                assert_eq!(
                    repl.call_function("attempt", vec![], PrintWriter::Stdout).unwrap(),
                    result
                );
                // Each host call interns its filename, but none of the rejected snippet's entries.
                expected["interns"]["strings"]
                    .as_array_mut()
                    .unwrap()
                    .push(format!("<python-input-{snippet}>").into());
                let after = to_value(&repl).unwrap();
                assert_eq!(after["interns"], expected["interns"]);
                assert_eq!(after["global_names"], expected["global_names"]);
            }

            *repl.tracker_mut() = ResourceTracker::default();
            let mut repl = round_trip_repl(&repl);
            assert_eq!(
                repl.call_function("attempt", vec![], PrintWriter::Stdout).unwrap(),
                MontyObject::none()
            );
        }
    }
}

/// A snippet rejected at compile time, after prepare has allocated its
/// global slots and the compiler has emitted its functions, must not consume
/// those `u16` ids. One successful snippet takes the session to within a few
/// ids of both caps, so a handful of rejected snippets would overflow them
/// if their ids leaked — cheaper than 65k feeds, and just as conclusive.
#[test]
fn repl_rejected_snippets_do_not_consume_slots_or_function_ids() {
    const HEADROOM: usize = 8;
    let mut prefill = String::new();
    for i in 0..usize::from(u16::MAX) + 1 - HEADROOM {
        write!(prefill, "def g_{i}():\n    pass\n").unwrap();
    }
    let (mut repl, _) = init_repl(&prefill);

    // Each would take four slots (input, function, global, `__name__`) and
    // two function ids; repeated rejections would overflow if either leaked.
    for i in 0..4 * HEADROOM {
        let code = format!(
            "def bad_{i}():\n    def inner():\n        return 1\n    return inner\nname_{i} = 1\n__name__ = 'x'"
        );
        let err = repl
            .feed_run(
                &code,
                vec![(format!("input_{i}"), MontyObject::int(1))],
                PrintWriter::Stdout,
            )
            .unwrap_err();
        assert_eq!(err.exc_type(), ExcType::NotImplementedError);
    }
    let mut repl = round_trip_repl(&repl);
    feed_run_print(&mut repl, "def h():\n    return g_0() is None\nok = h()").unwrap();
    assert_eq!(feed_run_print(&mut repl, "ok").unwrap(), MontyObject::bool(true));
}

#[test]
fn repl_progress_dump_load_roundtrip() {
    let (repl, _) = init_repl("");

    // With LoadGlobalCallable, ext_fn goes directly to FunctionCall
    let progress = repl.feed_start("ext_fn(20) + 22", vec![], PrintWriter::Stdout).unwrap();

    let loaded = round_trip_progress(&progress);

    let call = loaded.into_function_call().expect("expected function call");
    assert_eq!(call.args.args().collect::<Vec<_>>(), vec![MontyObject::int(20)]);

    let progress = call.resume(MontyObject::int(20), PrintWriter::Stdout).unwrap();
    let (mut repl, value) = progress.into_complete().expect("expected completion");
    assert_eq!(value, MontyObject::int(42));
    assert_eq!(feed_run_print(&mut repl, "z = 1").unwrap(), MontyObject::none());
    assert_eq!(feed_run_print(&mut repl, "z").unwrap(), MontyObject::int(1));
}

/// Internal implementations are appended only on first use, in either order, and survive dumps.
#[test]
fn repl_frozen_functions_are_interned_on_demand() {
    let calls = [
        ("functools.reduce", "functools.reduce(add, [1, 2, 3])"),
        ("functools._lru_cache_miss", "cached(2, 4)"),
    ];
    for calls in [calls, [calls[1], calls[0]]] {
        let (mut repl, _) =
            init_repl("import functools\ndef add(a, b):\n    return a + b\ncached = functools.cache(add)");
        let before = to_value(&repl).unwrap();
        assert_eq!(before["interns"]["functions"].as_array().unwrap().len(), 1);
        assert!(before["interns"]["frozen_functions"].as_object().unwrap().is_empty());
        repl = round_trip_repl(&repl);

        for (index, (name, code)) in calls.into_iter().enumerate() {
            assert_eq!(feed_run_print(&mut repl, code).unwrap(), MontyObject::int(6));
            let state = to_value(&repl).unwrap();
            let functions = state["interns"]["functions"].as_array().unwrap();
            assert_eq!(functions.len(), index + 2);
            assert_eq!(functions[0], before["interns"]["functions"][0]);
            assert_eq!(state["interns"]["frozen_functions"][name], index + 1);
            assert_eq!(
                state["interns"]["frozen_functions"].as_object().unwrap().len(),
                index + 1
            );

            repl = round_trip_repl(&repl);
            feed_run_print(&mut repl, "cached.cache_clear()").unwrap();
            assert_eq!(feed_run_print(&mut repl, code).unwrap(), MontyObject::int(6));
            let after = to_value(&repl).unwrap();
            assert_eq!(after["interns"]["functions"], state["interns"]["functions"]);
            assert_eq!(
                after["interns"]["frozen_functions"],
                state["interns"]["frozen_functions"]
            );
        }
    }
}

/// Restored registry entries identify implementation frames without function-local markers.
#[test]
fn repl_frozen_namespace_selection_survives_dumps() {
    let (mut repl, _) = init_repl(
        "import functools\ncached_locals = functools.cache(locals)\ndef check():\n    marker = 42\n    assert cached_locals() == {'marker': 42}\n    assert functools.reduce(eval, ['marker', None]) == 42\ncheck()",
    );
    for _ in 0..2 {
        repl = round_trip_repl(&repl);
        feed_run_print(&mut repl, "cached_locals.cache_clear()\ncheck()").unwrap();
    }
}

/// Frozen implementations retain a stable serialization order across repeated dump loads.
#[test]
fn repl_frozen_function_dump_bytes_are_stable() {
    let calls = [
        "functools.reduce(add, [1, 2, 3])",
        "cached(2, 4)",
        "next(iter(source))",
        "next(source, 0)",
    ];
    for calls in [calls, [calls[3], calls[2], calls[1], calls[0]]] {
        let (mut repl, result) = init_repl(&format!(
            "import functools\ndef add(a, b):\n    return a + b\ncached = functools.cache(add)\nclass Source:\n    def __iter__(self):\n        return self\n    def __next__(self):\n        return 6\nsource = Source()\n{}",
            calls.join("\n")
        ));
        assert_eq!(result, MontyObject::int(6));
        let bytes = dump("repl.py", None, &[], SessionRef::Idle(&repl)).unwrap();
        for _ in 0..32 {
            repl = round_trip_repl(&repl);
            assert_eq!(dump("repl.py", None, &[], SessionRef::Idle(&repl)).unwrap(), bytes);
        }
    }
}

/// Native map callbacks share a bounded dispatch stack; unwinding releases the budget for later calls.
#[test]
fn repl_nested_native_map_callbacks() {
    let (mut repl, _) = init_repl(
        "def nested(depth):\n    it = iter([42])\n    for _ in range(depth):\n        it = map(next, [it])\n    return next(it)",
    );
    for _ in 0..2 {
        let error = feed_run_print(&mut repl, "nested(16)").unwrap_err();
        assert_eq!(error.exc_type(), ExcType::RecursionError);
        assert_eq!(error.message().unwrap(), "maximum recursion depth exceeded");
        assert_eq!(feed_run_print(&mut repl, "nested(3)").unwrap(), MontyObject::int(42));
    }
}

/// A frozen frame is published even when the recursion limit rejects its first user callback.
#[test]
fn repl_frozen_admission_survives_callback_recursion_error() {
    for call in [
        "functools.reduce(add, [1, 2, 3])",
        "cached(6)",
        "next(iter(source))",
        "next(source, 0)",
    ] {
        let (mut repl, _) = init_repl(&format!(
            "import functools\ndef add(a, b):\n    return a + b\ndef identity(value):\n    return value\ncached = functools.cache(identity)\nclass Source:\n    def __iter__(self):\n        return self\n    def __next__(self):\n        return 6\nsource = Source()\ndef attempt():\n    try:\n        {call}\n    except RecursionError as exc:\n        return str(exc)"
        ));
        *repl.tracker_mut() = ResourceTracker::new(ResourceLimits::default().max_recursion_depth(1));
        let before = to_value(&repl).unwrap();
        for _ in 0..3 {
            let result = feed_run_print(&mut repl, "attempt()").unwrap();
            assert_eq!(result, MontyObject::string("maximum recursion depth exceeded"));
            let after = to_value(&repl).unwrap();
            assert_eq!(
                after["interns"]["functions"].as_array().unwrap().len(),
                before["interns"]["functions"].as_array().unwrap().len() + 1
            );
            assert_eq!(after["interns"]["frozen_functions"].as_object().unwrap().len(), 1);
        }
        *repl.tracker_mut() = ResourceTracker::default();
        let mut repl = round_trip_repl(&repl);
        assert_eq!(feed_run_print(&mut repl, call).unwrap(), MontyObject::int(6));
        assert_eq!(
            to_value(&repl).unwrap()["interns"]["frozen_functions"]
                .as_object()
                .unwrap()
                .len(),
            1
        );
    }
}

/// User recursion retains the same limit through each kind of frozen continuation, including after unwind.
#[test]
fn repl_frozen_callbacks_charge_only_user_frames() {
    for (setup, call, reset) in [
        (
            "def descend(n):\n    return cached(n - 1) if n else 42\ncached = functools.cache(descend)",
            "cached(remaining)",
            "cached.cache_clear()",
        ),
        (
            "def descend(acc, n):\n    return functools.reduce(descend, [n - 1], 0) if n else 42",
            "descend(0, remaining)",
            "",
        ),
        (
            "class Source:\n    def __iter__(self):\n        global remaining\n        if remaining:\n            remaining -= 1\n            return iter(self)\n        return self\n    def __next__(self):\n        raise StopIteration\nsource = Source()",
            "42 if iter(source) is source else 0",
            "",
        ),
        (
            "class Source:\n    def __next__(self):\n        global remaining\n        if remaining:\n            remaining -= 1\n            return next(self, 42)\n        raise StopIteration\nsource = Source()",
            "next(source, 42)",
            "",
        ),
    ] {
        let (mut repl, _) = init_repl(&format!("import functools\n{setup}"));
        *repl.tracker_mut() = ResourceTracker::new(ResourceLimits::default().max_recursion_depth(4));
        for depth in [0, 3, 4, 3] {
            let code = format!(
                "remaining = {depth}\n{reset}\ntry:\n    result = {call}\nexcept RecursionError as exc:\n    result = str(exc)\nresult"
            );
            let result = feed_run_print(&mut repl, &code).unwrap();
            let expected = if depth == 4 {
                MontyObject::string("maximum recursion depth exceeded")
            } else {
                MontyObject::int(42)
            };
            assert_eq!(result, expected, "{call}, depth={depth}");
        }
    }
}

/// Frozen code survives in-place compilation, idle dumps, and suspended REPL dumps.
#[test]
fn repl_frozen_reduce_survives_incremental_compilation_and_dumps() {
    let (mut repl, _) = init_repl("import functools\ndef add(a, b):\n    return a + b");
    assert_eq!(
        feed_run_print(&mut repl, "functools.reduce(add, [1, 2, 3])").unwrap(),
        MontyObject::int(6)
    );
    let repl = round_trip_repl(&repl);
    let progress = repl
        .feed_start(
            "functools.reduce(ext_fn, [1, 2, 3])",
            vec![("ext_fn".to_owned(), MontyObject::function("ext_fn".to_owned(), None))],
            PrintWriter::Stdout,
        )
        .unwrap();
    let loaded = round_trip_progress(&progress);

    for mut progress in [progress, loaded] {
        for (args, result) in [([1, 2], 3), ([3, 3], 6)] {
            let call = progress.into_function_call().expect("expected reduce callback");
            assert_eq!(call.function_name, "ext_fn");
            assert_eq!(
                call.args.args().collect::<Vec<_>>(),
                args.into_iter().map(MontyObject::int).collect::<Vec<_>>()
            );
            progress = call.resume(MontyObject::int(result), PrintWriter::Stdout).unwrap();
        }
        let (mut repl, value) = progress.into_complete().expect("expected completion");
        assert_eq!(value, MontyObject::int(6));
        feed_run_print(&mut repl, "def multiply(a, b):\n    return a * b").unwrap();
        assert_eq!(
            repl.call_function(
                "multiply",
                vec![MontyObject::int(6), MontyObject::int(7)],
                PrintWriter::Stdout
            )
            .unwrap(),
            MontyObject::int(42)
        );
        assert_eq!(
            feed_run_print(&mut repl, "functools.reduce(multiply, [2, 3, 4])").unwrap(),
            MontyObject::int(24)
        );
    }
}

/// A user iterator with observable acquisition, advancement, and reducer calls.
const SUSPENDABLE_ITERATOR: &str = r"
import functools

class Source:
    def __init__(self):
        self.iter_calls = 0
        self.next_calls = 0

    def __iter__(self):
        self.iter_calls += 1
        ext_fn('iter')
        return self

    def __next__(self):
        self.next_calls += 1
        ext_fn('next', self.next_calls)
        if self.next_calls > 3:
            raise StopIteration('done')
        return self.next_calls

def combine(a, b):
    ext_fn('reduce', a, b)
    return a + b

source = Source()
";

/// Direct builtin opcodes and indirect calls both retain validation and defaults across dumps.
#[test]
fn repl_frozen_iteration_survives_dumps() {
    for (get_iter, get_next) in [("iter", "next"), ("get_iter", "get_next")] {
        let (mut repl, _) = init_repl(SUSPENDABLE_ITERATOR);
        feed_run_print(&mut repl, "get_iter = iter\nget_next = next").unwrap();
        let code = format!(
            "iterator = {get_iter}(source)\nassert iterator is source\nend = []\nvalues = [{get_next}(iterator), {get_next}(iterator, end), {get_next}(iterator), {get_next}(iterator, end)]\nassert values[3] is end\n(values[:3], source.iter_calls, source.next_calls)"
        );
        let progress = repl.feed_start(&code, vec![], PrintWriter::Disabled).unwrap();
        let (repl, value) = resume_iteration_events(
            progress,
            [
                ("iter", vec![]),
                ("next", vec![1]),
                ("next", vec![2]),
                ("next", vec![3]),
                ("next", vec![4]),
            ],
        );
        assert_eq!(
            value,
            MontyObject::tuple([
                MontyObject::list([MontyObject::int(1), MontyObject::int(2), MontyObject::int(3)]),
                MontyObject::int(1),
                MontyObject::int(4),
            ])
        );
        let mut repl = round_trip_repl(&repl);
        assert_eq!(
            feed_run_print(&mut repl, "next(iter([42]), None)").unwrap(),
            MontyObject::int(42)
        );
    }
}

/// Loop and comprehension continuations retain acquisition, exhaustion targets and adaptor state.
#[test]
fn repl_suspendable_loops_and_adaptors_survive_dumps() {
    for (expression, stages, expected) in [
        ("source", vec![], vec![1, 2, 3]),
        ("map(transform, source)", vec!["map"], vec![10, 20, 30]),
        ("filter(accept, source)", vec!["filter"], vec![1, 3]),
        (
            "map(transform, filter(accept, source))",
            vec!["filter", "map"],
            vec![10, 30],
        ),
    ] {
        for comprehension in [false, true] {
            let (mut repl, _) = init_repl(SUSPENDABLE_ITERATOR);
            feed_run_print(&mut repl, "def transform(x):\n    ext_fn('map', x)\n    return x * 10\ndef accept(x):\n    ext_fn('filter', x)\n    return x % 2").unwrap();
            let code = if comprehension {
                format!("[item for item in {expression}]")
            } else {
                format!(
                    "values = []\nfor item in {expression}:\n    values.append(item)\nelse:\n    assert source.next_calls == 4\nvalues"
                )
            };
            let mut events = vec![("iter", vec![])];
            for item in 1..=4 {
                events.push(("next", vec![item]));
                if item <= 3 {
                    for stage in &stages {
                        if *stage != "map" || !stages.contains(&"filter") || item % 2 == 1 {
                            events.push((*stage, vec![item]));
                        }
                    }
                }
            }
            let progress = repl.feed_start(&code, vec![], PrintWriter::Disabled).unwrap();
            let (mut repl, value) = resume_iteration_events(progress, events);
            assert_eq!(value, MontyObject::list(expected.iter().copied().map(MontyObject::int)));
            assert_eq!(
                feed_run_print(&mut repl, "source.iter_calls").unwrap(),
                MontyObject::int(1)
            );
        }
    }
}

/// Host callables supplied directly to adaptors suspend without an intervening user frame.
#[test]
fn repl_suspendable_adaptor_host_callbacks() {
    for constructor in ["map", "filter"] {
        let (repl, _) = init_repl("");
        let mut progress = repl
            .feed_start(
                &format!("[x for x in {constructor}(callback, [1, 2, 3])]"),
                vec![("callback".to_owned(), MontyObject::function("callback", None))],
                PrintWriter::Disabled,
            )
            .unwrap();
        for item in 1..=3 {
            let restored = round_trip_progress(&progress);
            drop(progress.into_repl());
            let call = restored.into_function_call().unwrap();
            assert_eq!(call.function_name, "callback");
            assert_eq!(call.args.args().collect::<Vec<_>>(), vec![MontyObject::int(item)]);
            let result = if constructor == "map" {
                MontyObject::int(item * 10)
            } else {
                MontyObject::bool(item % 2 == 1)
            };
            progress = call.resume(result, PrintWriter::Disabled).unwrap();
        }
        let (_, value) = progress.into_complete().unwrap();
        let expected = if constructor == "map" {
            vec![10, 20, 30]
        } else {
            vec![1, 3]
        };
        assert_eq!(value, MontyObject::list(expected.into_iter().map(MontyObject::int)));
    }
}

/// Tail-called host callbacks preserve defaults and loop exhaustion without permanently exhausting map.
#[test]
fn repl_suspendable_native_map_exhaustion() {
    let (repl, _) = init_repl("");
    let mut progress = repl.feed_start(
        "mapped = map(callback, [1, 2, 3, 4])\nassert next(mapped, 'default') == 'default'\nassert [x for x in mapped] == [20]\nnext(mapped)",
        vec![("callback".to_owned(), MontyObject::function("callback", None))],
        PrintWriter::Disabled,
    ).unwrap();
    for item in 1..=4 {
        let restored = round_trip_progress(&progress);
        drop(progress.into_repl());
        let call = restored.into_function_call().unwrap();
        assert_eq!(call.args.args().collect::<Vec<_>>(), vec![MontyObject::int(item)]);
        let result = if item % 2 == 1 {
            ExtFunctionResult::Error(MontyException::new(
                ExcType::StopIteration,
                Some("callback stopped".to_owned()),
            ))
        } else {
            ExtFunctionResult::Return(MontyObject::int(item * 10))
        };
        progress = call.resume(result, PrintWriter::Disabled).unwrap();
    }
    let (_, value) = progress.into_complete().unwrap();
    assert_eq!(value, MontyObject::int(40));
}

/// The loop observes the outcome of `__next__`, not the host reply it was waiting for.
#[test]
fn repl_suspendable_advance_handles_host_exception_first() {
    let (repl, _) = init_repl(
        r"
class Source:
    def __init__(self): self.step = 0
    def __iter__(self): return self
    def __next__(self):
        self.step += 1
        try:
            ext_fn(self.step)
        except StopIteration:
            if self.step == 1: return 42
            raise
        finally:
            if self.step == 3: raise ValueError('from finally')
",
    );
    let mut progress = repl
        .feed_start(
            r"
s = Source()
items = [x for x in s]
try:
    for x in s: pass
except ValueError as exc:
    items.append(str(exc))
items
",
            vec![],
            PrintWriter::Disabled,
        )
        .unwrap();
    for step in 1..=3 {
        let restored = round_trip_progress(&progress);
        drop(progress.into_repl());
        let call = restored.into_function_call().unwrap();
        assert_eq!(call.args.args().collect::<Vec<_>>(), vec![MontyObject::int(step)]);
        progress = call
            .resume(
                ExtFunctionResult::Error(MontyException::new(ExcType::StopIteration, None)),
                PrintWriter::Disabled,
            )
            .unwrap();
    }
    assert_eq!(
        progress.into_complete().unwrap().1,
        MontyObject::list([MontyObject::int(42), MontyObject::string("from finally")])
    );
}

/// A tail-called constructor keeps its not-yet-initialized instance between the loop and the callee's locals.
#[test]
fn repl_suspendable_map_constructor() {
    let (repl, _) = init_repl("class Item:\n    def __init__(self, x): self.x = ext_fn(x)");
    let mut progress = repl
        .feed_start("[obj.x for obj in map(Item, [1, 2, 3])]", vec![], PrintWriter::Disabled)
        .unwrap();
    for reply in [
        ExtFunctionResult::Return(MontyObject::int(42)),
        ExtFunctionResult::Error(MontyException::new(ExcType::StopIteration, None)),
    ] {
        let restored = round_trip_progress(&progress);
        drop(progress.into_repl());
        progress = restored
            .into_function_call()
            .unwrap()
            .resume(reply, PrintWriter::Disabled)
            .unwrap();
    }
    assert_eq!(
        progress.into_complete().unwrap().1,
        MontyObject::list([MontyObject::int(42)])
    );
}

/// A restored host error in the body belongs to its call site, not to the preceding `ForIter`.
#[test]
fn repl_suspendable_loop_body_stop_iteration() {
    let (repl, _) = init_repl("def body(x):\n    return ext_fn(x)");
    let progress = repl.feed_start(
        "try:\n    for x in map(abs, [-1]):\n        body(x)\nexcept StopIteration as exc:\n    message = str(exc)\nelse:\n    assert False, 'body exhaustion was swallowed'\nmessage",
        vec![], PrintWriter::Disabled,
    ).unwrap();
    let loaded = round_trip_progress(&progress);
    drop(progress.into_repl());
    let call = loaded.into_function_call().unwrap();
    assert_eq!(call.args.args().collect::<Vec<_>>(), vec![MontyObject::int(1)]);
    let progress = call
        .resume(
            ExtFunctionResult::Error(MontyException::new(
                ExcType::StopIteration,
                Some("from body".to_owned()),
            )),
            PrintWriter::Disabled,
        )
        .unwrap();
    let (_, value) = progress.into_complete().unwrap();
    assert_eq!(value, MontyObject::string("from body"));
}

/// A saved lazy adaptor resumes in a later feed, with defaults applied after callback exhaustion.
#[test]
fn repl_suspendable_adaptor_idle_state_and_defaults() {
    for constructor in ["map(transform, source)", "filter(transform, source)"] {
        let (mut repl, _) = init_repl(SUSPENDABLE_ITERATOR);
        feed_run_print(&mut repl, "def transform(x):\n    ext_fn('callback', x)\n    if x == 1:\n        raise StopIteration('callback stopped')\n    return x").unwrap();
        let progress = repl
            .feed_start(&format!("adapted = {constructor}"), vec![], PrintWriter::Disabled)
            .unwrap();
        let (repl, _) = resume_iteration_events(progress, [("iter", vec![])]);
        let repl = round_trip_repl(&repl);
        let progress = repl
            .feed_start(
                "assert next(adapted, 'default') == 'default'\nnext(adapted)",
                vec![],
                PrintWriter::Disabled,
            )
            .unwrap();
        let (repl, value) = resume_iteration_events(
            progress,
            [
                ("next", vec![1]),
                ("callback", vec![1]),
                ("next", vec![2]),
                ("callback", vec![2]),
            ],
        );
        assert_eq!(value, MontyObject::int(2));
        let repl = round_trip_repl(&repl);
        let progress = repl
            .feed_start("[item for item in adapted]", vec![], PrintWriter::Disabled)
            .unwrap();
        let (_, value) =
            resume_iteration_events(progress, [("next", vec![3]), ("callback", vec![3]), ("next", vec![4])]);
        assert_eq!(value, MontyObject::list([MontyObject::int(3)]));
    }
}

/// Restore `zip` between rows and after it has consumed the first item of a row.
#[test]
fn repl_suspendable_zip_and_enumerate() {
    let (repl, _) = init_repl(SUSPENDABLE_ITERATOR);
    let progress = repl
        .feed_start(
            "pairs = zip([10, 20, 30], enumerate(source, start=9))\nassert source.next_calls == 0",
            vec![],
            PrintWriter::Disabled,
        )
        .unwrap();
    let (repl, _) = resume_iteration_events(progress, [("iter", vec![])]);
    let repl = round_trip_repl(&repl);
    let progress = repl.feed_start(
        "assert next(pairs) == (10, (9, 1))\nassert tuple(pairs) == ((20, (10, 2)), (30, (11, 3)))\nsource.next_calls",
        vec![],
        PrintWriter::Disabled,
    ).unwrap();
    let (_, value) = resume_iteration_events(progress, [("next", vec![1]), ("next", vec![2]), ("next", vec![3])]);
    assert_eq!(value, MontyObject::int(3));
}

#[test]
fn repl_suspendable_reversed_protocols() {
    let (repl, _) = init_repl(
        r"
class Hook:
    def __reversed__(self):
        ext_fn('reversed')
        return iter([42])

class Sequence:
    def __len__(self):
        ext_fn('len')
        return 3

    def __getitem__(self, index):
        ext_fn('getitem', index)
        if index == 1:
            raise IndexError('early end')
        return index
",
    );
    let progress = repl.feed_start(
        "assert list(reversed(Hook())) == [42]\nitems = reversed(Sequence())\nassert list(items) == [2]\nassert next(items, 99) == 99\n42",
        vec![],
        PrintWriter::Disabled,
    ).unwrap();
    let (_, value) = resume_iteration_events(
        progress,
        [
            ("reversed", vec![]),
            ("len", vec![]),
            ("getitem", vec![2]),
            ("getitem", vec![1]),
        ],
    );
    assert_eq!(value, MontyObject::int(42));
}

#[test]
fn repl_suspendable_enumerate_index_and_callable_iterator() {
    let (repl, _) = init_repl(
        r"
class Index:
    def __index__(self):
        ext_fn('index')
        return 2**63 - 1

i = 0

def step():
    global i
    i += 1
    ext_fn('step', i)
    if i == 3:
        raise StopIteration('finished')
    return i
",
    );
    let progress = repl.feed_start(
        "items = enumerate(iter(step, 99), start=Index())\nassert i == 0\nassert list(items) == [(2**63 - 1, 1), (2**63, 2)]\nassert next(items, None) is None\ni",
        vec![],
        PrintWriter::Disabled,
    ).unwrap();
    let (_, value) = resume_iteration_events(
        progress,
        [
            ("index", vec![]),
            ("step", vec![1]),
            ("step", vec![2]),
            ("step", vec![3]),
        ],
    );
    assert_eq!(value, MontyObject::int(3));
}

#[test]
fn repl_suspendable_builtin_consumers() {
    let source = format!("{SUSPENDABLE_ITERATOR}\ndef score(x):\n    ext_fn('key', x)\n    return -x");
    let iter = ("iter", vec![]);
    let pull = |n| ("next", vec![n]);
    let key = |n| ("key", vec![n]);
    for (expression, expected, events) in [
        (
            "all(source)",
            "True",
            vec![iter.clone(), pull(1), pull(2), pull(3), pull(4)],
        ),
        ("any(source)", "True", vec![iter.clone(), pull(1)]),
        (
            "sum(source, 10)",
            "16",
            vec![iter.clone(), pull(1), pull(2), pull(3), pull(4)],
        ),
        (
            "sum(map(lambda n: (1e30, 1.0, -1e30)[n - 1], source))",
            "1.0",
            vec![iter.clone(), pull(1), pull(2), pull(3), pull(4)],
        ),
        (
            "min(source, key=score)",
            "3",
            vec![iter.clone(), pull(1), key(1), pull(2), key(2), pull(3), key(3), pull(4)],
        ),
        (
            "max(source, key=score)",
            "1",
            vec![iter.clone(), pull(1), key(1), pull(2), key(2), pull(3), key(3), pull(4)],
        ),
        (
            "sorted(source, key=score)",
            "[3, 2, 1]",
            vec![iter, pull(1), pull(2), pull(3), pull(4), key(1), key(2), key(3)],
        ),
    ] {
        let (repl, _) = init_repl(&source);
        let code = format!("assert {expression} == {expected}\n42");
        let progress = repl.feed_start(&code, vec![], PrintWriter::Disabled).unwrap();
        let (_, value) = resume_iteration_events(progress, events);
        assert_eq!(value, MontyObject::int(42), "{expression}");
    }
}

#[test]
fn repl_suspendable_iterator_truth_tests() {
    let (repl, _) = init_repl(
        r"
import itertools

class Flag:
    def __bool__(self):
        ext_fn('bool')
        return False

class Size:
    def __len__(self):
        ext_fn('len')
        return 2
",
    );
    let progress = repl
        .feed_start(
            r"
assert all([Flag(), Size()]) is False
assert any([Flag(), Size()]) is True
assert list(filter(None, [Flag()])) == []
assert list(itertools.filterfalse(None, [Size(), 1])) == []
assert list(itertools.compress([1, 2], [Flag(), Size()])) == [2]
assert sorted([1, 2], reverse=Size()) == [2, 1]
42
",
            vec![],
            PrintWriter::Disabled,
        )
        .unwrap();
    let (_, value) = resume_iteration_events(
        progress,
        ["bool", "bool", "len", "bool", "len", "bool", "len", "len"].map(|slot| (slot, vec![])),
    );
    assert_eq!(value, MontyObject::int(42));
}

#[test]
fn repl_suspendable_itertools() {
    let setup = format!(
        "{SUSPENDABLE_ITERATOR}\nimport itertools as it\n\ndef key(x):\n    ext_fn('key', x)\n    return x // 2\n\ndef predicate(x):\n    ext_fn('pred', x)\n    return x < 2"
    );
    let pull = |n| ("next", vec![n]);
    let tested = |n| ("pred", vec![n]);
    let keyed = |n| ("key", vec![n]);
    let complete = vec![pull(1), pull(2), pull(3), pull(4)];
    for (expression, expected, events) in [
        ("list(it.pairwise(source))", "[(1, 2), (2, 3)]", complete.clone()),
        (
            "list(it.compress(source, [True, False, True]))",
            "[1, 3]",
            complete.clone(),
        ),
        (
            "list(it.islice(source, 1, 3))",
            "[2, 3]",
            vec![pull(1), pull(2), pull(3)],
        ),
        ("list(it.chain([0], source))", "[0, 1, 2, 3]", complete.clone()),
        (
            "list(it.chain.from_iterable(map(lambda n: [n], source)))",
            "[1, 2, 3]",
            complete.clone(),
        ),
        (
            "list(it.islice(it.cycle(source), 5))",
            "[1, 2, 3, 1, 2]",
            complete.clone(),
        ),
        (
            "list(it.takewhile(predicate, source))",
            "[1]",
            vec![pull(1), tested(1), pull(2), tested(2)],
        ),
        (
            "list(it.dropwhile(predicate, source))",
            "[2, 3]",
            vec![pull(1), tested(1), pull(2), tested(2), pull(3), pull(4)],
        ),
        (
            "list(it.filterfalse(predicate, source))",
            "[2, 3]",
            vec![pull(1), tested(1), pull(2), tested(2), pull(3), tested(3), pull(4)],
        ),
        (
            "list(it.starmap(key, map(lambda n: (n,), source)))",
            "[0, 1, 1]",
            vec![pull(1), keyed(1), pull(2), keyed(2), pull(3), keyed(3), pull(4)],
        ),
        (
            "list(it.accumulate(source, combine))",
            "[1, 3, 6]",
            vec![
                pull(1),
                pull(2),
                ("reduce", vec![1, 2]),
                pull(3),
                ("reduce", vec![3, 3]),
                pull(4),
            ],
        ),
        (
            "list(it.batched(source, 2))",
            "[(1, 2), (3,)]",
            vec![pull(1), pull(2), pull(3), pull(4), pull(5)],
        ),
        (
            "list(it.zip_longest(source, [9]))",
            "[(1, 9), (2, None), (3, None)]",
            complete.clone(),
        ),
        (
            "list(it.combinations(source, 2))",
            "[(1, 2), (1, 3), (2, 3)]",
            complete.clone(),
        ),
        (
            "list(it.combinations_with_replacement(source, 2))",
            "[(1, 1), (1, 2), (1, 3), (2, 2), (2, 3), (3, 3)]",
            complete.clone(),
        ),
        (
            "list(it.permutations(source, 1))",
            "[(1,), (2,), (3,)]",
            complete.clone(),
        ),
        ("list(it.product([0], source))", "[(0, 1), (0, 2), (0, 3)]", complete),
        (
            "[(k, list(g)) for k, g in it.groupby(source, key)]",
            "[(0, [1]), (1, [2, 3])]",
            vec![
                pull(1),
                keyed(1),
                pull(2),
                keyed(2),
                pull(3),
                keyed(3),
                pull(4),
                pull(5),
            ],
        ),
    ] {
        let (repl, _) = init_repl(&setup);
        let code = format!("assert {expression} == {expected}\n42");
        let progress = repl.feed_start(&code, vec![], PrintWriter::Disabled).unwrap();
        let (_, value) = resume_iteration_events(progress, once(("iter", vec![])).chain(events));
        assert_eq!(value, MontyObject::int(42), "{expression}");
    }
}

#[test]
fn repl_suspendable_tee_restores_and_releases_in_progress_reads() {
    let setup = format!("{SUSPENDABLE_ITERATOR}\nimport itertools");
    let (repl, _) = init_repl(&setup);
    let progress = repl
        .feed_start("a, b = itertools.tee(source)", vec![], PrintWriter::Disabled)
        .unwrap();
    let (repl, _) = resume_iteration_events(progress, [("iter", vec![]), ("iter", vec![])]);
    let progress = repl.feed_start("next(a)", vec![], PrintWriter::Disabled).unwrap();
    let restored = round_trip_progress(&progress);
    let abandoned = progress.into_repl();
    let progress = abandoned
        .feed_start(
            "assert next(b) == 2\nassert next(a) == 2\n42",
            vec![],
            PrintWriter::Disabled,
        )
        .unwrap();
    let (_, value) = resume_iteration_events(progress, [("next", vec![2])]);
    assert_eq!(value, MontyObject::int(42));

    let (repl, value) = resume_iteration_events(restored, [("next", vec![1])]);
    assert_eq!(value, MontyObject::int(1));
    let progress = repl
        .feed_start(
            "assert next(b) == 1\nassert list(a) == [2, 3]\nassert list(b) == [2, 3]\n42",
            vec![],
            PrintWriter::Disabled,
        )
        .unwrap();
    let (_, value) = resume_iteration_events(progress, (2..=5).map(|n| ("next", vec![n])));
    assert_eq!(value, MontyObject::int(42));
}

/// Errors at every acquisition/advancement/callback suspension unwind pending loop continuations.
#[test]
fn repl_suspendable_loop_failure_and_abandonment() {
    let setup = format!("{SUSPENDABLE_ITERATOR}\ndef transform(x):\n    ext_fn('callback', x)\n    return x");
    for (expression, stages) in [
        ("source", 5),
        ("map(transform, source)", 8),
        ("filter(transform, source)", 8),
        ("map(transform, [1, 2, 3])", 3),
        ("filter(transform, [1, 2, 3])", 3),
    ] {
        for fail_at in 0..stages {
            let (repl, _) = init_repl(&setup);
            let code = format!(
                "try:\n    values = [x for x in {expression}]\nexcept ValueError as exc:\n    assert str(exc) == 'host failed'\nelse:\n    assert False, 'expected host failure'\nassert [x for x in [1, 2]] == [1, 2]\n42"
            );
            let mut progress = repl.feed_start(&code, vec![], PrintWriter::Disabled).unwrap();
            for _ in 0..fail_at {
                let call = progress.into_function_call().unwrap();
                progress = call.resume(MontyObject::none(), PrintWriter::Disabled).unwrap();
            }
            let loaded = round_trip_progress(&progress);
            let mut abandoned = progress.into_repl();
            assert_eq!(
                feed_run_print(&mut abandoned, "[x for x in [42]]").unwrap(),
                MontyObject::list([MontyObject::int(42)])
            );
            let complete = loaded
                .into_function_call()
                .unwrap()
                .resume(
                    ExtFunctionResult::Error(MontyException::new(ExcType::ValueError, Some("host failed".to_owned()))),
                    PrintWriter::Disabled,
                )
                .unwrap();
            let (_, value) = complete.into_complete().unwrap();
            assert_eq!(value, MontyObject::int(42));
        }
    }
}

/// Task switches preserve a loop whose mapped callback starts nested async execution.
#[test]
fn repl_suspendable_adaptor_task_switches() {
    let (repl, _) = init_repl(
        r"
import asyncio

async def work(x):
    await ext_fn('work', x)
    return x * 10

def transform(x):
    return asyncio.run(work(x))
",
    );
    let mut progress = repl
        .feed_start("[x for x in map(transform, [1, 2])]", vec![], PrintWriter::Disabled)
        .unwrap();
    for item in [1, 2] {
        let restored = round_trip_progress(&progress);
        drop(progress.into_repl());
        let call = restored.into_function_call().unwrap();
        assert_eq!(
            call.args.args().collect::<Vec<_>>(),
            vec![MontyObject::string("work"), MontyObject::int(item)]
        );
        let call_id = call.call_id;
        let waiting = call.resume_pending(PrintWriter::Disabled).unwrap();
        let restored = round_trip_progress(&waiting);
        drop(waiting.into_repl());
        progress = restored
            .into_resolve_futures()
            .unwrap()
            .resume(
                vec![(call_id, ExtFunctionResult::Return(MontyObject::none()))],
                PrintWriter::Disabled,
            )
            .unwrap();
    }
    let (_, value) = progress.into_complete().unwrap();
    assert_eq!(value, MontyObject::list([MontyObject::int(10), MontyObject::int(20)]));
}

/// A strict probe can detect a length mismatch after a host-raised `StopIteration`.
#[test]
fn repl_suspendable_strict_adaptor_host_exhaustion() {
    for (adaptor, sources, expected_error) in [
        (
            "map",
            "pow, [1], Source()",
            Some("map() argument 2 is shorter than argument 1"),
        ),
        ("map", "pow, [], Source()", None),
        (
            "zip",
            "[1], Source()",
            Some("zip() argument 2 is shorter than argument 1"),
        ),
        ("zip", "[], Source()", None),
    ] {
        let (repl, _) = init_repl(
            "class Source:\n    def __iter__(self):\n        return self\n    def __next__(self):\n        return ext_fn()",
        );
        let code = if let Some(message) = expected_error {
            format!(
                "try:\n    [x for x in {adaptor}({sources}, strict=True)]\nexcept ValueError as exc:\n    assert str(exc) == '{message}'\nelse:\n    assert False, 'expected length mismatch'\n42"
            )
        } else {
            format!("assert [x for x in {adaptor}({sources}, strict=True)] == []\n42")
        };
        let progress = repl.feed_start(&code, vec![], PrintWriter::Disabled).unwrap();
        let restored = round_trip_progress(&progress);
        drop(progress.into_repl());
        let complete = restored
            .into_function_call()
            .unwrap()
            .resume(
                ExtFunctionResult::Error(MontyException::new(
                    ExcType::StopIteration,
                    Some("host exhausted".to_owned()),
                )),
                PrintWriter::Disabled,
            )
            .unwrap();
        let (_, value) = complete.into_complete().unwrap();
        assert_eq!(value, MontyObject::int(42));
    }
}

/// Reduce can suspend during acquisition, initial seeding, later advancement, and callbacks.
#[test]
fn repl_frozen_reduce_iterator_survives_dumps() {
    for initial in [None, Some(10)] {
        let (repl, _) = init_repl(SUSPENDABLE_ITERATOR);
        let code = if let Some(initial) = initial {
            format!("functools.reduce(combine, source, {initial})")
        } else {
            "functools.reduce(combine, source)".to_owned()
        };
        let mut events = vec![("iter", vec![])];
        let mut accumulator = initial;
        for item in 1..=4 {
            events.push(("next", vec![item]));
            if item <= 3 {
                accumulator = Some(if let Some(accumulator) = accumulator {
                    events.push(("reduce", vec![accumulator, item]));
                    accumulator + item
                } else {
                    item
                });
            }
        }
        let progress = repl.feed_start(&code, vec![], PrintWriter::Disabled).unwrap();
        let (mut repl, value) = resume_iteration_events(progress, events);
        assert_eq!(value, MontyObject::int(initial.unwrap_or(0) + 6));
        assert_eq!(
            feed_run_print(&mut repl, "source.iter_calls").unwrap(),
            MontyObject::int(1)
        );
        assert_eq!(
            feed_run_print(&mut repl, "source.next_calls").unwrap(),
            MontyObject::int(4)
        );
    }
}

/// Restoring suspended cache, reduce and iterator frames does not consume the callback's recursion budget.
#[test]
fn repl_frozen_recursion_budget_survives_dumps() {
    let (mut repl, _) = init_repl(SUSPENDABLE_ITERATOR);
    feed_run_print(&mut repl, "cached_reduce = functools.cache(functools.reduce)").unwrap();
    *repl.tracker_mut() = ResourceTracker::new(ResourceLimits::default().max_recursion_depth(2));
    let progress = repl.feed_start(
        "assert iter(source) is source\nassert cached_reduce(combine, source) == 6\nassert next(source, 42) == 42\n42",
        vec![],
        PrintWriter::Disabled,
    ).unwrap();
    let (mut repl, value) = resume_iteration_events(
        progress,
        [
            ("iter", vec![]),
            ("iter", vec![]),
            ("next", vec![1]),
            ("next", vec![2]),
            ("reduce", vec![1, 2]),
            ("next", vec![3]),
            ("reduce", vec![3, 3]),
            ("next", vec![4]),
            ("next", vec![5]),
        ],
    );
    assert_eq!(value, MontyObject::int(42));
    assert_eq!(
        feed_run_print(&mut repl, "def check():\n    return 42\ncheck()").unwrap(),
        MontyObject::int(42)
    );
}

/// Task switches preserve the user-frame budget while a chain of cache misses awaits a gather.
#[test]
fn repl_frozen_recursion_budget_survives_task_switches() {
    for fail in [false, true] {
        let (mut repl, _) = init_repl(
            r"
import asyncio
import functools

def identity(value):
    return value

async def work(n):
    value = await ext_fn(n)
    return identity(value)

async def main():
    try:
        values = await asyncio.gather(work(1), work(2))
    except ValueError as exc:
        assert str(exc) == 'host failed'
        return identity(42)
    return identity(sum(values))

run = asyncio.run
for _ in range(32):
    run = functools.lru_cache(0)(run)
",
        );
        *repl.tracker_mut() = ResourceTracker::new(ResourceLimits::default().max_recursion_depth(2));
        let mut progress = repl.feed_start("run(main())", vec![], PrintWriter::Disabled).unwrap();
        let mut call_ids = Vec::new();
        for n in [1, 2] {
            let restored = round_trip_progress(&progress);
            drop(progress.into_repl());
            let call = restored.into_function_call().expect("expected asynchronous host call");
            assert_eq!(call.args.args().collect::<Vec<_>>(), vec![MontyObject::int(n)]);
            call_ids.push(call.call_id);
            progress = call.resume_pending(PrintWriter::Disabled).unwrap();
        }
        for (i, call_id) in call_ids.into_iter().enumerate() {
            let restored = round_trip_progress(&progress);
            drop(progress.into_repl());
            let pending = restored.into_resolve_futures().expect("expected pending futures");
            let result = if fail && i == 1 {
                ExtFunctionResult::Error(MontyException::new(ExcType::ValueError, Some("host failed".to_owned())))
            } else {
                ExtFunctionResult::Return(MontyObject::int(if i == 0 { 20 } else { 22 }))
            };
            progress = pending.resume(vec![(call_id, result)], PrintWriter::Disabled).unwrap();
        }
        let (mut repl, value) = progress.into_complete().expect("expected completed gather");
        assert_eq!(value, MontyObject::int(42));
        assert_eq!(
            feed_run_print(&mut repl, "identity(identity(42))").unwrap(),
            MontyObject::int(42)
        );
    }
}

/// Every pending call owns ordinary frame locals that can be abandoned or unwound after restoring.
#[test]
fn repl_frozen_iteration_failure_and_abandonment() {
    let mut errors = Vec::new();
    for expression in [
        "iter(source)",
        "next(source, ['fallback'])",
        "functools.reduce(combine, source)",
    ] {
        let (repl, _) = init_repl(SUSPENDABLE_ITERATOR);
        let progress = repl.feed_start(expression, vec![], PrintWriter::Disabled).unwrap();
        let loaded = round_trip_progress(&progress);
        let mut repl = progress.into_repl();
        assert_eq!(feed_run_print(&mut repl, "1 + 2").unwrap(), MontyObject::int(3));

        let error = loaded
            .into_function_call()
            .unwrap()
            .resume(
                ExtFunctionResult::Error(MontyException::new(ExcType::ValueError, Some("host failed".to_owned()))),
                PrintWriter::Disabled,
            )
            .unwrap_err();
        errors.push(error.error.to_string());
        let mut repl = error.repl;
        assert_eq!(feed_run_print(&mut repl, "1 + 2").unwrap(), MontyObject::int(3));
    }
    assert_snapshot!(errors.join("\n\n"), @r#"
    Traceback (most recent call last):
      File "<python-input-1>", line 1, in <module>
        iter(source)
        ~~~~~~~~~~~~
      File "<python-input-0>", line 11, in __iter__
        ext_fn('iter')
        ~~~~~~~~~~~~~~
    ValueError: host failed

    Traceback (most recent call last):
      File "<python-input-1>", line 1, in <module>
        next(source, ['fallback'])
        ~~~~~~~~~~~~~~~~~~~~~~~~~~
      File "<python-input-0>", line 16, in __next__
        ext_fn('next', self.next_calls)
        ~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~
    ValueError: host failed

    Traceback (most recent call last):
      File "<python-input-1>", line 1, in <module>
        functools.reduce(combine, source)
        ~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~
      File "<python-input-0>", line 11, in __iter__
        ext_fn('iter')
        ~~~~~~~~~~~~~~
    ValueError: host failed
    "#);
}

/// Host errors after suspension preserve the narrow acquisition and exhaustion handlers.
#[test]
fn repl_frozen_iteration_host_errors() {
    let mut errors = Vec::new();
    for (expression, response) in [
        (
            "iter(Broken())",
            ExtFunctionResult::Return(MontyObject::list([MontyObject::int(1)])),
        ),
        (
            "next(Broken())",
            ExtFunctionResult::Error(MontyException::new(
                ExcType::StopIteration,
                Some("host stopped".to_owned()),
            )),
        ),
        (
            "next(Broken(), ['fallback'])",
            ExtFunctionResult::Error(MontyException::new(
                ExcType::TypeError,
                Some("advance failed".to_owned()),
            )),
        ),
        (
            "functools.reduce(ext_fn, Broken())",
            ExtFunctionResult::Error(MontyException::new(
                ExcType::TypeError,
                Some("acquisition failed".to_owned()),
            )),
        ),
        (
            "functools.reduce(ext_fn, [1, 2])",
            ExtFunctionResult::Error(MontyException::new(
                ExcType::StopIteration,
                Some("callback stopped".to_owned()),
            )),
        ),
    ] {
        let (repl, _) = init_repl(
            "import functools\nclass Broken:\n    def __iter__(self):\n        return ext_fn()\n    def __next__(self):\n        return ext_fn()",
        );
        let progress = repl
            .feed_start(
                expression,
                vec![("ext_fn".to_owned(), MontyObject::function("ext_fn", None))],
                PrintWriter::Disabled,
            )
            .unwrap();
        let loaded = round_trip_progress(&progress);
        drop(progress.into_repl());
        let error = loaded
            .into_function_call()
            .unwrap()
            .resume(response, PrintWriter::Disabled)
            .unwrap_err();
        errors.push(error.error.to_string());
        let mut repl = error.repl;
        assert_eq!(
            feed_run_print(&mut repl, "list([1, 2])").unwrap(),
            MontyObject::list([MontyObject::int(1), MontyObject::int(2)])
        );
    }
    assert_snapshot!(errors.join("\n\n"), @r#"
    Traceback (most recent call last):
      File "<python-input-1>", line 1, in <module>
        iter(Broken())
        ~~~~~~~~~~~~~~
    TypeError: Broken.__iter__() must return an iterator, not list

    Traceback (most recent call last):
      File "<python-input-1>", line 1, in <module>
        next(Broken())
        ~~~~~~~~~~~~~~
      File "<python-input-0>", line 6, in __next__
        return ext_fn()
               ~~~~~~~~
    StopIteration: host stopped

    Traceback (most recent call last):
      File "<python-input-1>", line 1, in <module>
        next(Broken(), ['fallback'])
        ~~~~~~~~~~~~~~~~~~~~~~~~~~~~
      File "<python-input-0>", line 6, in __next__
        return ext_fn()
               ~~~~~~~~
    TypeError: advance failed

    Traceback (most recent call last):
      File "<python-input-1>", line 1, in <module>
        functools.reduce(ext_fn, Broken())
        ~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~
    TypeError: reduce() arg 2 must support iteration

    Traceback (most recent call last):
      File "<python-input-1>", line 1, in <module>
        functools.reduce(ext_fn, [1, 2])
        ~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~
    StopIteration: callback stopped
    "#);

    let (mut repl, _) = init_repl("end = ['fallback']");
    repl.feed_run(
        "class Iterator:\n    __next__ = ext_fn",
        vec![("ext_fn".to_owned(), MontyObject::function("ext_fn", None))],
        PrintWriter::Disabled,
    )
    .unwrap();
    let progress = repl
        .feed_start("next(Iterator(), end) is end", vec![], PrintWriter::Disabled)
        .unwrap();
    let call = progress.into_function_call().unwrap();
    let progress = call
        .resume(
            ExtFunctionResult::Error(MontyException::new(ExcType::StopIteration, None)),
            PrintWriter::Disabled,
        )
        .unwrap();
    let (_, value) = progress.into_complete().unwrap();
    assert_eq!(value, MontyObject::bool(true));
}

/// First and later advances distinguish host exhaustion from errors, with either initial-value form.
#[test]
fn repl_frozen_reduce_host_exhaustion() {
    for initial in [None, Some(10)] {
        for items in 0..=2 {
            for error_type in [ExcType::StopIteration, ExcType::TypeError] {
                let (repl, _) = init_repl(
                    "import functools\nclass Source:\n    def __iter__(self):\n        return self\n    def __next__(self):\n        return ext_fn()",
                );
                let expression = if let Some(initial) = initial {
                    format!("functools.reduce(max, Source(), {initial})")
                } else {
                    "functools.reduce(max, Source())".to_owned()
                };
                let mut progress = repl.feed_start(&expression, vec![], PrintWriter::Disabled).unwrap();
                for item in 1..=items {
                    let call = progress.into_function_call().unwrap();
                    progress = call.resume(MontyObject::int(item), PrintWriter::Disabled).unwrap();
                }
                let loaded = round_trip_progress(&progress);
                drop(progress.into_repl());
                let result = loaded.into_function_call().unwrap().resume(
                    ExtFunctionResult::Error(MontyException::new(error_type, Some("advance failed".to_owned()))),
                    PrintWriter::Disabled,
                );
                let mut repl = if error_type == ExcType::StopIteration && (initial.is_some() || items > 0) {
                    let (repl, value) = result.unwrap().into_complete().unwrap();
                    assert_eq!(value, MontyObject::int(initial.unwrap_or(items)));
                    repl
                } else {
                    let error = result.unwrap_err();
                    assert_eq!(error.error.exc_type(), ExcType::TypeError);
                    allow_duplicates! {
                        if error_type == ExcType::StopIteration {
                            assert_snapshot!(error.error.message().unwrap(), @"reduce() of empty iterable with no initial value");
                        } else {
                            assert_snapshot!(error.error.message().unwrap(), @"advance failed");
                        }
                    }
                    error.repl
                };
                assert_eq!(feed_run_print(&mut repl, "1 + 2").unwrap(), MontyObject::int(3));
            }
        }
    }
}

/// OS suspensions in user protocol methods preserve their conversion effects through dumps.
#[test]
fn repl_frozen_iteration_os_calls() {
    let (repl, _) = init_repl(
        r"
from pathlib import Path
class Iterator:
    def __init__(self):
        self.done = False
    def __iter__(self):
        assert Path('/iter').exists()
        return self
    def __next__(self):
        if self.done:
            raise StopIteration
        self.done = True
        return Path('/next').exists()
",
    );
    let mut progress = repl
        .feed_start(
            "it = iter(Iterator())\n(next(it, None), next(it, None))",
            vec![],
            PrintWriter::Disabled,
        )
        .unwrap();
    for path in ["/iter", "/next"] {
        let loaded = round_trip_progress(&progress);
        drop(progress.into_repl());
        let ReplProgress::OsCall(call) = loaded else {
            panic!("expected an OS call")
        };
        assert_eq!(call.function_call.name(), "Path.exists");
        assert_eq!(
            call.function_call.clone().to_args().args().collect::<Vec<_>>(),
            vec![MontyObject::path(path)]
        );
        progress = call.resume(MontyObject::bool(true), PrintWriter::Disabled).unwrap();
    }
    let (_, value) = progress.into_complete().unwrap();
    assert_eq!(
        value,
        MontyObject::tuple([MontyObject::bool(true), MontyObject::none()])
    );
}

/// Native iterators need no continuation frame, even when the caller has spent its frame budget.
#[test]
fn repl_native_iteration_needs_no_additional_frame() {
    let (mut repl, _) = init_repl(
        "def consume():\n    it = iter([42])\n    assert next(it) == 42\n    assert next(it, None) is None\n    assert [x for x in map(abs, range(-2, 1))][0] == 2\n    assert list(iter([1]))[0] == 1\n    assert [x for x in filter(None, [0, 1])][0] == 1\n    assert len(list(iter(range(1)))) == 1\n    assert next(zip([1], [2]))[0] == 1\n    assert next(enumerate(range(1)))[0] == 0\n    assert list(reversed([1, 2]))[0] == 2\n    return 42",
    );
    *repl.tracker_mut() = ResourceTracker::new(ResourceLimits::default().max_recursion_depth(1));
    assert_eq!(feed_run_print(&mut repl, "consume()").unwrap(), MontyObject::int(42));
    assert!(
        to_value(&repl).unwrap()["interns"]["frozen_functions"]
            .as_object()
            .unwrap()
            .is_empty()
    );
}

/// Restores each suspension and discards its original before answering the expected host call.
fn resume_iteration_events(
    mut progress: ReplProgress,
    events: impl IntoIterator<Item = (&'static str, Vec<i64>)>,
) -> (MontyRepl, MontyObject) {
    for (stage, args) in events {
        let loaded = round_trip_progress(&progress);
        drop(progress.into_repl());
        let call = loaded.into_function_call().expect("expected iterator or reducer call");
        assert_eq!(call.function_name, "ext_fn");
        let mut expected = vec![MontyObject::string(stage)];
        expected.extend(args.into_iter().map(MontyObject::int));
        assert_eq!(call.args.args().collect::<Vec<_>>(), expected);
        progress = call.resume(MontyObject::none(), PrintWriter::Disabled).unwrap();
    }
    progress.into_complete().expect("expected completed iteration")
}

/// Directly cached host calls retain their pending store through idle and running dumps.
#[test]
fn repl_frozen_cache_miss_survives_dumps() {
    let (mut repl, _) = init_repl("import functools");
    repl.feed_run(
        "cached = functools.lru_cache(maxsize=1)(ext_fn)",
        vec![("ext_fn".to_owned(), MontyObject::function("ext_fn".to_owned(), None))],
        PrintWriter::Disabled,
    )
    .unwrap();
    let repl = round_trip_repl(&repl);
    let progress = repl
        .feed_start(
            "[cached(1, scale=2), cached(1, scale=2), cached(2, scale=3)]",
            vec![],
            PrintWriter::Disabled,
        )
        .unwrap();
    let loaded = round_trip_progress(&progress);
    for mut progress in [progress, loaded] {
        for (arg, scale, result) in [(1, 2, 2), (2, 3, 6)] {
            // Also capture the second miss after the first has populated the cache.
            let restored = round_trip_progress(&progress);
            drop(progress.into_repl());
            let call = restored.into_function_call().expect("expected cache miss");
            assert_eq!(call.function_name, "ext_fn");
            assert_eq!(call.args.args().collect::<Vec<_>>(), vec![MontyObject::int(arg)]);
            assert_eq!(
                call.args
                    .kwargs()
                    .map(|(key, value)| (key.to_owned(), value.to_owned()))
                    .collect::<Vec<_>>(),
                vec![(MontyObject::string("scale".to_owned()), MontyObject::int(scale))]
            );
            progress = call.resume(MontyObject::int(result), PrintWriter::Disabled).unwrap();
        }
        let (repl, value) = progress.into_complete().expect("expected completion");
        assert_eq!(
            value,
            MontyObject::list(vec![MontyObject::int(2), MontyObject::int(2), MontyObject::int(6)])
        );
        let mut repl = round_trip_repl(&repl);
        feed_run_print(&mut repl, "def later():\n    return cached(2, scale=3)").unwrap();
        assert_eq!(feed_run_print(&mut repl, "later()").unwrap(), MontyObject::int(6));
        assert_eq!(
            feed_run_print(&mut repl, "tuple(cached.cache_info())").unwrap(),
            MontyObject::tuple(vec![
                MontyObject::int(2),
                MontyObject::int(2),
                MontyObject::int(1),
                MontyObject::int(1)
            ])
        );
        let progress = repl
            .feed_start("cached(1, scale=2)", vec![], PrintWriter::Disabled)
            .unwrap();
        let call = progress.into_function_call().expect("evicted key must miss");
        drop(call.into_repl());
    }
}

/// Neither hits nor misses charge recursion for their internal implementation frames.
#[test]
fn repl_cache_calls_need_no_additional_recursion_budget() {
    let limits = ResourceLimits::default().max_recursion_depth(1);
    let mut repl = MontyRepl::new("repl.py", ResourceTracker::new(limits), CompileOptions::default());
    feed_run_print(&mut repl, "import functools\ncached = functools.cache(abs)\ncached(-1)").unwrap();
    feed_run_print(
        &mut repl,
        "def hit():\n    return cached(-1)\ndef miss():\n    return cached(-2)",
    )
    .unwrap();
    assert_eq!(feed_run_print(&mut repl, "hit()").unwrap(), MontyObject::int(1));
    assert_eq!(feed_run_print(&mut repl, "miss()").unwrap(), MontyObject::int(2));
    assert_eq!(
        feed_run_print(&mut repl, "cached.cache_info().currsize").unwrap(),
        MontyObject::int(2)
    );
    feed_run_print(&mut repl, "for _ in range(32):\n    cached = functools.cache(cached)").unwrap();
    assert_eq!(feed_run_print(&mut repl, "miss()").unwrap(), MontyObject::int(2));
    assert_eq!(
        repl.call_function("cached", vec![MontyObject::int(-3)], PrintWriter::Disabled)
            .unwrap(),
        MontyObject::int(3)
    );
}

/// Failed or abandoned frozen calls never store a result; neither exposes an implementation frame.
#[test]
fn repl_frozen_cache_failure_and_abandonment() {
    let (mut repl, _) = init_repl("import functools");
    repl.feed_run(
        "cached = functools.cache(ext_fn)",
        vec![("ext_fn".to_owned(), MontyObject::function("ext_fn".to_owned(), None))],
        PrintWriter::Disabled,
    )
    .unwrap();
    let progress = repl.feed_start("cached(1)", vec![], PrintWriter::Disabled).unwrap();
    let loaded = round_trip_progress(&progress);
    let mut repl = progress.into_repl();
    assert_eq!(
        feed_run_print(&mut repl, "tuple(cached.cache_info())").unwrap(),
        MontyObject::tuple(vec![
            MontyObject::int(0),
            MontyObject::int(1),
            MontyObject::none(),
            MontyObject::int(0)
        ])
    );
    let error = loaded
        .into_function_call()
        .unwrap()
        .resume(
            ExtFunctionResult::Error(MontyException::new(ExcType::ValueError, Some("host failed".to_owned()))),
            PrintWriter::Disabled,
        )
        .unwrap_err();
    assert_snapshot!(error.error, @r#"
    Traceback (most recent call last):
      File "<python-input-2>", line 1, in <module>
        cached(1)
        ~~~~~~~~~
    ValueError: host failed
    "#);
    let mut repl = error.repl;
    assert_eq!(
        feed_run_print(&mut repl, "tuple(cached.cache_info())").unwrap(),
        MontyObject::tuple(vec![
            MontyObject::int(0),
            MontyObject::int(1),
            MontyObject::none(),
            MontyObject::int(0)
        ])
    );
    let progress = repl.feed_start("cached(1)", vec![], PrintWriter::Disabled).unwrap();
    let call = progress.into_function_call().expect("failed call must miss again");
    let progress = call.resume(MontyObject::int(42), PrintWriter::Disabled).unwrap();
    let (mut repl, _) = progress.into_complete().unwrap();
    assert_eq!(feed_run_print(&mut repl, "cached(1)").unwrap(), MontyObject::int(42));
}

/// A suspended or abandoned snippet keeps its runtime-created globals and RNG state.
#[test]
fn repl_start_run_pending_resolve_futures_roundtrip() {
    let (mut repl, _) = init_repl("import random");
    feed_run_print(
        &mut repl,
        r"
async def main():
    value = await foo()
    return value + 1
",
    )
    .unwrap();

    let progress = repl
        .feed_start(
            "random.seed(42)\nexec('shared = [21]')\nawait main()",
            vec![],
            PrintWriter::Stdout,
        )
        .unwrap();
    // With LoadGlobalCallable, foo() goes directly to FunctionCall
    let call = progress.into_function_call().expect("expected function call");
    let call_id = call.call_id;

    let progress = call.resume_pending(PrintWriter::Stdout).unwrap();
    let mut abandoned = round_trip_progress(&progress).into_repl();
    let read_state = "(shared[0], random.random())";
    let expected = MontyObject::tuple([MontyObject::int(21), MontyObject::float(0.639_426_798_457_883_7)]);
    assert_eq!(feed_run_print(&mut abandoned, read_state).unwrap(), expected);

    let loaded = round_trip_progress(&progress);
    let state = loaded.into_resolve_futures().expect("expected resolve futures");
    assert_eq!(state.pending_call_ids(), &[call_id]);

    let progress = state
        .resume(
            vec![(call_id, ExtFunctionResult::Return(MontyObject::int(41)))],
            PrintWriter::Stdout,
        )
        .unwrap();
    let (mut repl, value) = progress.into_complete().expect("expected completion");
    assert_eq!(value, MontyObject::int(42));
    assert_eq!(feed_run_print(&mut repl, read_state).unwrap(), expected);
}

#[test]
fn repl_start_runtime_error_preserves_repl_state() {
    // Simulate an agent loop: create variables, then a later snippet raises.
    // The REPL must survive so subsequent snippets can access prior variables.
    let (repl, _) = init_repl("x = 10");

    // Snippet that sets a new variable then raises — returned via ReplStartError.
    let err = repl
        .feed_start("y = 20\nraise ValueError('boom')", vec![], PrintWriter::Stdout)
        .expect_err("expected ReplStartError");
    let ReplStartError { mut repl, error } = *err;
    assert_eq!(error.exc_type(), ExcType::ValueError);
    assert_eq!(error.message(), Some("boom"));

    // Variables from BEFORE the error snippet survive.
    assert_eq!(feed_run_print(&mut repl, "x").unwrap(), MontyObject::int(10));
    // Variable assigned BEFORE the raise within the erroring snippet also survives.
    assert_eq!(feed_run_print(&mut repl, "y").unwrap(), MontyObject::int(20));
    // New snippets continue to work normally.
    assert_eq!(feed_run_print(&mut repl, "x + y + 12").unwrap(), MontyObject::int(42));
}

#[test]
fn repl_start_runtime_error_during_external_call_preserves_repl_state() {
    // An external function returns an error, which should come back as ReplStartError
    // with the REPL session preserved.
    let (repl, _) = init_repl("z = 99");

    let progress = repl.feed_start("ext_fn(1)", vec![], PrintWriter::Stdout).unwrap();
    let call = progress.into_function_call().expect("expected function call");

    // Resume with an exception from the external function.
    let exc = MontyException::new(ExcType::RuntimeError, Some("ext failed".to_string()));
    let err = call
        .resume(ExtFunctionResult::Error(exc), PrintWriter::Stdout)
        .expect_err("expected ReplStartError");
    let ReplStartError { mut repl, error } = *err;
    assert_eq!(error.exc_type(), ExcType::RuntimeError);

    // Variable from before the error is still accessible.
    assert_eq!(feed_run_print(&mut repl, "z").unwrap(), MontyObject::int(99));
}

#[test]
fn repl_class_instance_method_call_yields_function_call_with_instance_id() {
    // Create a REPL with a host class instance input and call a method on it.
    // This exercises the MethodCall path in repl.rs handle_repl_vm_result.
    let point = MontyObject::class_instance(
        MontyObject::class_type("Point", MontyUuid::from_u128(7), true, true, []),
        MontyUuid::from_u128(42),
        [
            (MontyObject::string("x".to_string()), MontyObject::int(1)),
            (MontyObject::string("y".to_string()), MontyObject::int(2)),
        ],
    );

    let repl = MontyRepl::new("repl.py", ResourceTracker::default(), CompileOptions::default());

    // Calling point.sum() should yield a FunctionCall routed by instance_id.
    // Pass the instance as an input to feed_start() so it gets a namespace slot.
    let progress = repl
        .feed_start("point.sum()", vec![("point".to_string(), point)], PrintWriter::Stdout)
        .unwrap();
    let call = progress.into_function_call().expect("expected method call");

    assert_eq!(call.function_name, "sum");
    assert_eq!(
        call.object_id,
        Some(MontyUuid::from_u128(42)),
        "should be a method call on instance 42"
    );
    assert_eq!(call.args.args().len(), 0, "receiver must not be included in args");

    // Resume with a return value (sum of x + y = 3)
    let progress = call.resume(MontyObject::int(3), PrintWriter::Stdout).unwrap();
    let (mut repl, value) = progress.into_complete().expect("expected completion");
    assert_eq!(value, MontyObject::int(3));

    // Verify REPL state is preserved after method call
    assert_eq!(feed_run_print(&mut repl, "1 + 1").unwrap(), MontyObject::int(2));
}

/// `hasattr()` / `getattr(obj, name, default)` suspend a lazy lookup carrying
/// a pending effect that shapes the answer on resume, and the effect must
/// survive a dump/restore of the suspended session (including a heap-owning
/// `getattr()` default).
#[test]
fn repl_hasattr_getattr_lookup_effects_survive_dump() {
    let point = host_point();
    let repl = MontyRepl::new("repl.py", ResourceTracker::default(), CompileOptions::default());
    let code = "(hasattr(point, 'dims'), hasattr(point, 'nope'), getattr(point, 'nope', 7), \
                getattr(point, 'nope', [1]), getattr(point, 'dims', 0))";
    let mut progress = repl
        .feed_start(code, vec![("point".to_string(), point)], PrintWriter::Stdout)
        .unwrap();

    // (name, answer, round-trip through the dump format first)
    let steps = [
        ("dims", NameLookupResult::Value(MontyObject::int(2)), true),
        ("nope", NameLookupResult::Undefined, true),
        ("nope", NameLookupResult::Undefined, true),
        ("nope", NameLookupResult::Undefined, true),
        ("dims", NameLookupResult::Value(MontyObject::int(2)), false),
    ];
    for (name, answer, round_trip) in steps {
        let progress_in = if round_trip {
            let restored = round_trip_progress(&progress);
            drop(progress.into_name_lookup().unwrap().into_repl());
            restored
        } else {
            progress
        };
        let lookup = progress_in
            .into_name_lookup()
            .expect("expected a lazy attribute lookup");
        assert_eq!(lookup.name, name);
        assert_eq!(lookup.object_id(), Some(MontyUuid::from_u128(42)));
        progress = lookup.resume(answer, PrintWriter::Stdout).unwrap();
    }
    let (_repl, value) = progress.into_complete().expect("expected completion");
    assert_eq!(
        value,
        MontyObject::tuple([
            MontyObject::bool(true),
            MontyObject::bool(false),
            MontyObject::int(7),
            MontyObject::list([MontyObject::int(1)]),
            MontyObject::int(2),
        ])
    );
}

/// A class pattern on a host object reads each attribute as its own lookup:
/// an eager attribute (`x`) is served locally, a lazy one suspends to the host,
/// where a served value matches and `Undefined` fails the case, and the
/// suspended pattern survives a dump/restore mid-way through.
#[test]
fn repl_class_pattern_host_lookup_suspends_and_resumes() {
    let point = MontyObject::class_instance(
        host_point_class_type("Point", []),
        MontyUuid::from_u128(42),
        [(MontyObject::string("x".to_owned()), MontyObject::int(1))],
    );
    let repl = MontyRepl::new("repl.py", ResourceTracker::default(), CompileOptions::default());
    let code = [
        "Point = point.__class__",
        "results = []",
        "match point:",
        "    case Point(x=x, nope=n):",
        "        results.append(('nope', x, n))",
        "    case Point(x=x, dims=d, depth=z):",
        "        results.append(('dims', x, d, z))",
        "    case Point():",
        "        results.append('bare')",
        "results",
    ]
    .join("\n");
    let mut progress = repl
        .feed_start(&code, vec![("point".to_string(), point)], PrintWriter::Stdout)
        .unwrap();
    // (name, answer, round-trip through the dump format first)
    let steps = [
        ("nope", NameLookupResult::Undefined, false),
        ("dims", NameLookupResult::Value(MontyObject::int(2)), true),
        ("depth", NameLookupResult::Value(MontyObject::int(3)), false),
    ];
    for (name, answer, round_trip) in steps {
        let progress_in = if round_trip {
            let restored = round_trip_progress(&progress);
            drop(progress.into_name_lookup().unwrap().into_repl());
            restored
        } else {
            progress
        };
        let lookup = progress_in
            .into_name_lookup()
            .expect("expected a lazy attribute lookup");
        assert_eq!(lookup.name, name);
        assert_eq!(lookup.object_id(), Some(MontyUuid::from_u128(42)));
        progress = lookup.resume(answer, PrintWriter::Stdout).unwrap();
    }
    let (mut repl, value) = progress.into_complete().expect("expected completion");
    assert_eq!(
        value,
        MontyObject::list([MontyObject::tuple([
            MontyObject::string("dims".to_owned()),
            MontyObject::int(1),
            MontyObject::int(2),
            MontyObject::int(3),
        ])])
    );
    assert_eq!(feed_run_print(&mut repl, "1 + 1").unwrap(), MontyObject::int(2));
}

/// A lazy lookup answered with a host exception raises it where the
/// attribute was read: `hasattr()` / `getattr()` defaults only cover
/// `Undefined` (CPython swallows only `AttributeError` there), so the error
/// reaches the sandbox `try/except` — and the session stays usable.
#[test]
fn repl_lookup_error_raises_in_sandbox() {
    let point = host_point();
    let repl = MontyRepl::new("repl.py", ResourceTracker::default(), CompileOptions::default());
    let code = [
        "caught = []",
        "for read in (lambda: point.boom, lambda: hasattr(point, 'boom'), lambda: getattr(point, 'boom', 7)):",
        "    try:",
        "        read()",
        "    except KeyError as e:",
        "        caught.append(str(e))",
        "caught",
    ]
    .join("\n");
    let mut progress = repl
        .feed_start(&code, vec![("point".to_string(), point)], PrintWriter::Stdout)
        .unwrap();
    for _ in 0..3 {
        let lookup = progress.into_name_lookup().expect("expected a lazy attribute lookup");
        assert_eq!(lookup.name, "boom");
        assert_eq!(lookup.object_id(), Some(MontyUuid::from_u128(42)));
        let error = MontyException::new(ExcType::KeyError, Some("boom".to_owned()));
        progress = lookup
            .resume(NameLookupResult::Error(error), PrintWriter::Stdout)
            .unwrap();
    }
    let (mut repl, value) = progress.into_complete().expect("expected completion");
    assert_eq!(
        value,
        MontyObject::list(vec![MontyObject::string("'boom'".to_owned()); 3])
    );
    assert_eq!(feed_run_print(&mut repl, "1 + 1").unwrap(), MontyObject::int(2));
}

/// An uncaught lookup error ends the snippet with a traceback pointing at
/// the read, and a namespace lookup answered with an error raises the same
/// way (no `NameError`).
#[test]
fn repl_lookup_error_uncaught_has_traceback() {
    let point = host_point();
    let repl = MontyRepl::new("repl.py", ResourceTracker::default(), CompileOptions::default());
    let progress = repl
        .feed_start(
            "x = 1
point.boom",
            vec![("point".to_string(), point)],
            PrintWriter::Stdout,
        )
        .unwrap();
    let lookup = progress.into_name_lookup().unwrap();
    let error = MontyException::new(ExcType::KeyError, Some("boom".to_owned()));
    let err = lookup
        .resume(NameLookupResult::Error(error), PrintWriter::Stdout)
        .unwrap_err();
    assert_snapshot!(err.error.to_string(), @r#"
    Traceback (most recent call last):
      File "<python-input-0>", line 2, in <module>
        point.boom
        ~~~~~~~~~~
    KeyError: boom
    "#);
    // the session keeps the globals the snippet set before raising
    let mut repl = err.repl;
    assert_eq!(feed_run_print(&mut repl, "x").unwrap(), MontyObject::int(1));

    let progress = repl.feed_start("missing", vec![], PrintWriter::Stdout).unwrap();
    let lookup = progress.into_name_lookup().unwrap();
    assert_eq!(lookup.name, "missing");
    let error = MontyException::new(ExcType::PermissionError, Some("no lookups".to_owned()));
    let err = lookup
        .resume(NameLookupResult::Error(error), PrintWriter::Stdout)
        .unwrap_err();
    assert_snapshot!(err.error.to_string(), @r#"
    Traceback (most recent call last):
      File "<python-input-2>", line 1, in <module>
        missing
        ~~~~~~~
    PermissionError: no lookups
    "#);
}

/// A host-defined `Point` instance with lazy attributes, for lookup tests.
fn host_point() -> MontyObject {
    host_point_instance(42)
}

/// A host `Point` instance (class id 7) with the given instance id and an
/// attr-less class branch, as the bindings send instances.
fn host_point_instance(instance_id: u128) -> MontyObject {
    MontyObject::class_instance(
        host_point_class_type("Point", []),
        MontyUuid::from_u128(instance_id),
        [],
    )
}

/// The host `Point` class (id 7) as a type input, with eager class attrs.
fn host_point_type(attrs: Vec<(MontyObject, MontyObject)>) -> MontyObject {
    host_point_class_type("Point", attrs)
}

/// The class type object for host class id 7 under `name`.
fn host_point_class_type(name: &str, attrs: impl IntoIterator<Item = (MontyObject, MontyObject)>) -> MontyObject {
    MontyObject::class_type(name, MontyUuid::from_u128(7), true, true, attrs)
}

/// `{name: int}` eager attrs.
fn int_attrs(pairs: &[(&str, i64)]) -> Vec<(MontyObject, MontyObject)> {
    pairs
        .iter()
        .map(|(k, v)| (MontyObject::string((*k).to_owned()), MontyObject::int(*v)))
        .collect()
}

/// The sandbox keeps one type object per host class uuid: instances share it,
/// `type(x)` / `__class__` return it, a `ClassType` input with the same id
/// resolves to it (its eager attrs land on the shared entry), and
/// `isinstance` / `dataclasses.is_dataclass` see through it.
#[test]
fn repl_host_class_type_is_one_object_per_class() {
    let mut repl = MontyRepl::new("repl.py", ResourceTracker::default(), CompileOptions::default());
    feed_run_print(&mut repl, "from dataclasses import is_dataclass").unwrap();
    let inputs = vec![
        ("a".to_owned(), host_point_instance(42)),
        ("b".to_owned(), host_point_instance(43)),
        ("Point".to_owned(), host_point_type(int_attrs(&[("SIDES", 4)]))),
    ];
    let code = "(type(a) is type(b), type(a) is Point, type(a) == Point, type(a).SIDES, a.__class__ is Point, \
                isinstance(a, Point), isinstance(a, (int, Point)), isinstance(1, Point), isinstance(a, int), \
                is_dataclass(Point), is_dataclass(a), repr(type(a)))";
    assert_eq!(
        repl.feed_run(code, inputs, PrintWriter::Stdout).unwrap(),
        MontyObject::tuple([
            MontyObject::bool(true),
            MontyObject::bool(true),
            MontyObject::bool(true),
            MontyObject::int(4),
            MontyObject::bool(true),
            MontyObject::bool(true),
            MontyObject::bool(true),
            MontyObject::bool(false),
            MontyObject::bool(false),
            MontyObject::bool(true),
            MontyObject::bool(true),
            MontyObject::string("<class 'Point'>".to_owned()),
        ])
    );
}

/// Eager class attrs carried on an instance's class branch reach `type(x)`.
#[test]
fn repl_host_class_attrs_visible_via_type_from_instance_branch() {
    let mut repl = MontyRepl::new("repl.py", ResourceTracker::default(), CompileOptions::default());
    let attrs = vec![(
        MontyObject::string("KIND".to_owned()),
        MontyObject::string("pt".to_owned()),
    )];
    let instance = MontyObject::class_instance(host_point_class_type("Point", attrs), MontyUuid::from_u128(42), []);
    let value = repl
        .feed_run("type(x).KIND", vec![("x".to_owned(), instance)], PrintWriter::Stdout)
        .unwrap();
    assert_eq!(value, MontyObject::string("pt".to_owned()));
}

/// A re-sent class type refreshes the shared entry: non-empty eager attrs
/// replace the old set, an empty set (an instance's class branch) leaves it
/// alone, and the name follows the host.
#[test]
fn repl_host_class_type_attrs_refresh_on_resend() {
    let mut repl = MontyRepl::new("repl.py", ResourceTracker::default(), CompileOptions::default());
    let point = |attrs| vec![("Point".to_owned(), host_point_type(attrs))];
    assert_eq!(
        repl.feed_run("Point.SIDES", point(int_attrs(&[("SIDES", 4)])), PrintWriter::Stdout)
            .unwrap(),
        MontyObject::int(4)
    );
    let a = vec![("a".to_owned(), host_point_instance(42))];
    assert_eq!(
        repl.feed_run("(type(a) is Point, Point.SIDES)", a, PrintWriter::Stdout)
            .unwrap(),
        MontyObject::tuple([MontyObject::bool(true), MontyObject::int(4)])
    );
    let again = vec![("Point2".to_owned(), host_point_type(int_attrs(&[("SIDES", 5)])))];
    assert_eq!(
        repl.feed_run(
            "(Point2 is Point, Point.SIDES, type(a).SIDES)",
            again,
            PrintWriter::Stdout
        )
        .unwrap(),
        MontyObject::tuple([MontyObject::bool(true), MontyObject::int(5), MontyObject::int(5)])
    );
    let renamed = host_point_class_type("Renamed", []);
    assert_eq!(
        repl.feed_run(
            "(r is Point, type(a).__name__, type(a).__qualname__, Point.SIDES)",
            vec![("r".to_owned(), renamed)],
            PrintWriter::Stdout
        )
        .unwrap(),
        MontyObject::tuple([
            MontyObject::bool(true),
            MontyObject::string("Renamed".to_owned()),
            MontyObject::string("Renamed".to_owned()),
            MontyObject::int(5),
        ])
    );
}

/// Host type objects hash and compare by class id alone, so they work as
/// dict keys and set members across `type(x)` and `ClassType` inputs.
#[test]
fn repl_host_class_types_hash_and_eq_by_id() {
    let mut repl = MontyRepl::new("repl.py", ResourceTracker::default(), CompileOptions::default());
    let other = MontyObject::class_type("Other", MontyUuid::from_u128(8), true, false, []);
    let inputs = vec![
        ("a".to_owned(), host_point_instance(42)),
        ("Point".to_owned(), host_point_type(vec![])),
        ("Other".to_owned(), other),
    ];
    let code = "d = {type(a): 1}\nd[Point] = 2\n\
                (len(d), d[type(a)], hash(type(a)) == hash(Point), type(a) in {Point}, type(a) == Other, Point != Other)";
    assert_eq!(
        repl.feed_run(code, inputs, PrintWriter::Stdout).unwrap(),
        MontyObject::tuple([
            MontyObject::int(1),
            MontyObject::int(2),
            MontyObject::bool(true),
            MontyObject::bool(true),
            MontyObject::bool(false),
            MontyObject::bool(true),
        ])
    );
}

/// The host type index is derived state: after a dump/restore the shared
/// entry still resolves, and re-sending the class reuses it.
#[test]
fn repl_host_class_type_survives_dump_restore() {
    let mut repl = MontyRepl::new("repl.py", ResourceTracker::default(), CompileOptions::default());
    let inputs = vec![
        ("a".to_owned(), host_point_instance(42)),
        ("b".to_owned(), host_point_instance(43)),
        ("Point".to_owned(), host_point_type(int_attrs(&[("SIDES", 4)]))),
    ];
    feed_run_print(&mut repl, "x = 1").unwrap();
    repl.feed_run("x = 2", inputs, PrintWriter::Stdout).unwrap();
    let mut restored = round_trip_repl(&repl);
    assert_eq!(
        feed_run_print(&mut restored, "(type(a) is type(b), type(a) is Point, type(a).SIDES)").unwrap(),
        MontyObject::tuple([MontyObject::bool(true), MontyObject::bool(true), MontyObject::int(4)])
    );
    let again = vec![("P".to_owned(), host_point_type(vec![]))];
    assert_eq!(
        restored
            .feed_run("(P is Point, P.SIDES)", again, PrintWriter::Stdout)
            .unwrap(),
        MontyObject::tuple([MontyObject::bool(true), MontyObject::int(4)])
    );
}

/// A `__class__` entry in the instance's attrs — sent by the host or assigned
/// by sandbox code — never shadows the shared type object.
#[test]
fn repl_host_class_dunder_class_ignores_attrs() {
    let mut repl = MontyRepl::new("repl.py", ResourceTracker::default(), CompileOptions::default());
    let inputs = vec![(
        "a".to_owned(),
        MontyObject::class_instance(
            host_point_class_type("Point", []),
            MontyUuid::from_u128(42),
            int_attrs(&[("__class__", 5)]),
        ),
    )];
    let code = "before = a.__class__ is type(a)\na.__class__ = 6\n(before, a.__class__ is type(a))";
    assert_eq!(
        repl.feed_run(code, inputs, PrintWriter::Stdout).unwrap(),
        MontyObject::tuple([MontyObject::bool(true), MontyObject::bool(true)])
    );
}

/// The shared type entry is owned by its instances and by whoever holds
/// `type(x)`: it is freed with the last holder, and no sooner.
#[cfg(feature = "ref-count-return")]
#[test]
fn repl_host_class_type_freed_with_last_holder() {
    let control = {
        let mut repl = MontyRepl::new("repl.py", ResourceTracker::default(), CompileOptions::default());
        feed_run_print(&mut repl, "x = 1").unwrap();
        repl.heap_entry_count()
    };
    let mut repl = MontyRepl::new("repl.py", ResourceTracker::default(), CompileOptions::default());
    let inputs = vec![
        ("a".to_owned(), host_point_instance(42)),
        ("b".to_owned(), host_point_instance(43)),
        ("Point".to_owned(), host_point_type(vec![])),
    ];
    repl.feed_run("x = 1\nt = type(a)", inputs, PrintWriter::Stdout)
        .unwrap();
    feed_run_print(&mut repl, "a = b = Point = None").unwrap();
    // Only the type entry remains, kept alive by `t` and still usable.
    assert_eq!(repl.heap_entry_count(), control + 1);
    assert_eq!(
        feed_run_print(&mut repl, "t.__name__").unwrap(),
        MontyObject::string("Point".to_owned())
    );
    feed_run_print(&mut repl, "t = None").unwrap();
    assert_eq!(repl.heap_entry_count(), control);
}

/// Abandoning a suspended snippet via `into_repl` keeps its globals but
/// releases everything else in flight — the operand stack and the heap-owning
/// `getattr()` default here — so the session heap ends up exactly as if the
/// snippet had stopped before suspending.
#[cfg(feature = "ref-count-return")]
#[test]
fn repl_abandoned_lookup_releases_in_flight_state() {
    let inputs = || vec![("point".to_string(), host_point())];
    let control = {
        let mut repl = MontyRepl::new("repl.py", ResourceTracker::default(), CompileOptions::default());
        repl.feed_run("x = [0]", inputs(), PrintWriter::Stdout).unwrap();
        repl.heap_entry_count()
    };

    let repl = MontyRepl::new("repl.py", ResourceTracker::default(), CompileOptions::default());
    let progress = repl
        .feed_start(
            "x = [0]\n[[1], getattr(point, 'nope', [2, [3]])]",
            inputs(),
            PrintWriter::Stdout,
        )
        .unwrap();
    let repl = progress
        .into_name_lookup()
        .expect("expected a lazy attribute lookup")
        .into_repl();
    assert_eq!(repl.heap_entry_count(), control);
}

#[cfg(feature = "ref-count-return")]
#[test]
fn repl_unknown_frozenset_method_releases_arguments() {
    for call in [
        "frozen.missing([1])",
        "frozen.missing([1], {'nested': [2]})",
        "frozen.missing([1], {'nested': [2]}, ([],))",
        "frozen.missing([1], nested=[2])",
    ] {
        let (mut repl, _) = init_repl("frozen = frozenset({('heap-backed member',)})");
        let baseline = repl.heap_entry_count();

        let error = feed_run_print(&mut repl, call).expect_err("unknown methods must raise AttributeError");
        assert_eq!(error.exc_type(), ExcType::AttributeError, "{call}");
        assert_eq!(
            error.message(),
            Some("'frozenset' object has no attribute 'missing'"),
            "{call}"
        );
        assert_eq!(repl.heap_entry_count(), baseline, "{call}: arguments must be released");
        assert_eq!(feed_run_print(&mut repl, "len(frozen)").unwrap(), MontyObject::int(1));
    }
}

/// A sandbox class or instance the host hands back (by the uuid it crossed
/// out with) resolves to the original object rather than a host-backed copy,
/// including after a dump/restore rebuilds the uuid index; one the sandbox has
/// since freed is rejected instead.
#[test]
fn repl_sandbox_objects_round_trip_by_identity() {
    let (mut repl, _) = init_repl("class Foo:\n    def __init__(self):\n        self.x = 1\nfoo = Foo()");
    let instance = feed_run_print(&mut repl, "foo").unwrap();
    let (class_object, instance_id) = split_instance(&instance);
    assert!(matches!(unstable::root_node(&class_object), MontyNode::ClassType(class) if !class.host_defined));
    // The class itself crosses out as repr text; its wire type (as carried by
    // the instance) is what a host can hand back.

    let checks = "(back is foo, cls is Foo, isinstance(back, cls), back.x)";
    let inputs = vec![("back".to_owned(), instance.clone()), ("cls".to_owned(), class_object)];
    let expected = MontyObject::tuple([
        MontyObject::bool(true),
        MontyObject::bool(true),
        MontyObject::bool(true),
        MontyObject::int(1),
    ]);
    let progress = repl.feed_start(checks, inputs.clone(), PrintWriter::Stdout).unwrap();
    let (repl, value) = progress.into_complete().expect("expected completion");
    assert_eq!(value, expected);

    // The index is derived state: a restored heap must resolve the same ids.
    let restored = round_trip_repl(&repl);
    let progress = restored.feed_start(checks, inputs, PrintWriter::Stdout).unwrap();
    let (mut restored, value) = progress.into_complete().expect("expected completion");
    assert_eq!(value, expected);

    // Once the instance is freed its id is unknown; a host copy would be wrong.
    feed_run_print(&mut restored, "foo = back = None").unwrap();
    let err = restored
        .feed_start("back", vec![("back".to_owned(), instance)], PrintWriter::Stdout)
        .expect_err("expected ReplStartError");
    assert_eq!(
        err.error.to_string(),
        format!("RuntimeError: invalid input type: sandbox instance of 'Foo' (id {instance_id}) no longer exists")
    );
}

/// Edge cases of resolving host-supplied ids against live sandbox objects:
/// values nested in containers, the (ignored) attrs payload, ids of the wrong
/// kind, an instance kept alive by a cycle until the collector runs, and a
/// class freed after its instances.
#[test]
fn repl_sandbox_object_resolution_edge_cases() {
    // Collect cycles at every checkpoint so the collector path is exercised.
    let tracker = ResourceTracker::new(ResourceLimits::default().gc_interval(1));
    let mut repl = MontyRepl::new("repl.py", tracker, CompileOptions::default());
    feed_run_print(
        &mut repl,
        "class Foo:\n    def __init__(self):\n        self.x = 1\nfoo = Foo()",
    )
    .unwrap();
    let instance = feed_run_print(&mut repl, "foo").unwrap();
    let (class_object, instance_id) = split_instance(&instance);
    let complete = |repl: MontyRepl, code: &str, inputs: Vec<(String, MontyObject)>| {
        let progress = repl.feed_start(code, inputs, PrintWriter::Stdout).unwrap();
        progress.into_complete().expect("expected completion")
    };
    let start_error = |repl: MontyRepl, input: MontyObject| {
        let err = repl
            .feed_start("value", vec![("value".to_owned(), input)], PrintWriter::Stdout)
            .expect_err("expected ReplStartError");
        let ReplStartError { repl, error } = *err;
        (repl, error.to_string())
    };

    // Nested in containers, carrying a stale attrs payload that is ignored.
    let edited = MontyObject::class_instance(
        class_object.clone(),
        instance_id,
        [(MontyObject::string("x".to_owned()), MontyObject::int(99))],
    );
    let inputs = vec![
        ("items".to_owned(), MontyObject::list([edited.clone()])),
        (
            "mapping".to_owned(),
            MontyObject::dict([(MontyObject::string("k".to_owned()), edited)]),
        ),
    ];
    let (repl, value) = complete(repl, "(items[0] is foo, mapping['k'] is foo, foo.x)", inputs);
    assert_eq!(
        value,
        MontyObject::tuple([MontyObject::bool(true), MontyObject::bool(true), MontyObject::int(1)])
    );

    // An id of the wrong kind never resolves: with a host origin it becomes a
    // host-backed copy, with a sandbox origin it is rejected.
    let MontyNode::ClassType(class) = unstable::root_node(&class_object).clone() else {
        panic!("expected a class type object");
    };
    let class_as_instance = |host_defined: bool| {
        MontyObject::class_instance(
            MontyObject::class_type(class.name.clone(), class.id, host_defined, class.is_dataclass, []),
            class.id,
            [],
        )
    };
    let instance_as_type = |host_defined: bool| {
        MontyObject::class_type(class.name.clone(), instance_id, host_defined, class.is_dataclass, [])
    };
    let inputs = vec![
        ("a".to_owned(), class_as_instance(true)),
        ("b".to_owned(), instance_as_type(true)),
    ];
    let code = "(a is foo, isinstance(a, Foo), type(a).__name__, b is Foo, b == Foo, b.__name__)";
    let (repl, value) = complete(repl, code, inputs);
    assert_eq!(
        value,
        MontyObject::tuple([
            MontyObject::bool(false),
            MontyObject::bool(false),
            MontyObject::string("Foo".to_owned()),
            MontyObject::bool(false),
            MontyObject::bool(false),
            MontyObject::string("Foo".to_owned()),
        ])
    );
    let (repl, error) = start_error(repl, class_as_instance(false));
    assert_eq!(
        error,
        format!(
            "RuntimeError: invalid input type: sandbox instance of 'Foo' (id {}) no longer exists",
            class.id
        )
    );
    let (mut repl, error) = start_error(repl, instance_as_type(false));
    assert_eq!(
        error,
        format!("RuntimeError: invalid input type: sandbox class 'Foo' (id {instance_id}) no longer exists")
    );

    // A cycle keeps the instance alive past its last binding, so its id still
    // resolves; the collector frees it and the id is forgotten.
    feed_run_print(&mut repl, "foo.me = foo\nfoo = None").unwrap();
    let (mut repl, value) = complete(repl, "back.x", vec![("back".to_owned(), instance.clone())]);
    assert_eq!(value, MontyObject::int(1));
    feed_run_print(&mut repl, "back = items = mapping = None\n[i for i in range(300)]").unwrap();
    let (repl, error) = start_error(repl, instance);
    assert_eq!(
        error,
        format!("RuntimeError: invalid input type: sandbox instance of 'Foo' (id {instance_id}) no longer exists")
    );

    // The class resolves while alive and is forgotten once freed.
    let (mut repl, value) = complete(repl, "cls is Foo", vec![("cls".to_owned(), class_object.clone())]);
    assert_eq!(value, MontyObject::bool(true));
    feed_run_print(&mut repl, "cls = Foo = None").unwrap();
    let (_repl, error) = start_error(repl, class_object);
    assert_eq!(
        error,
        format!(
            "RuntimeError: invalid input type: sandbox class 'Foo' (id {}) no longer exists",
            class.id
        )
    );
}

#[test]
fn repl_start_new_external_function_in_later_block() {
    // Verify that an external function never referenced in prior blocks can be
    // called for the first time in a later REPL snippet.
    let (mut repl, _) = init_repl("x = 10");

    feed_run_print(&mut repl, "y = x + 5").unwrap();

    // Now call a brand-new external function that was never mentioned before.
    let progress = repl.feed_start("new_ext(y)", vec![], PrintWriter::Stdout).unwrap();
    let call = progress.into_function_call().expect("expected function call");
    assert_eq!(call.function_name, "new_ext");
    assert_eq!(call.args.args().collect::<Vec<_>>(), vec![MontyObject::int(15)]);

    let progress = call.resume(MontyObject::int(100), PrintWriter::Stdout).unwrap();
    let (mut repl, value) = progress.into_complete().expect("expected completion");
    assert_eq!(value, MontyObject::int(100));

    // REPL state from before the external call is still intact.
    assert_eq!(feed_run_print(&mut repl, "x").unwrap(), MontyObject::int(10));
    assert_eq!(feed_run_print(&mut repl, "y").unwrap(), MontyObject::int(15));
}

// ===========================================================================
// Function-call mode — calling Python functions from Rust
// ===========================================================================

/// Helper to create a REPL session pre-seeded with code for function calling.
fn repl_with_code(code: &str) -> MontyRepl {
    let mut repl = MontyRepl::new("session_test.py", ResourceTracker::default(), CompileOptions::default());
    repl.feed_run(code, vec![], PrintWriter::Stdout).unwrap();
    repl
}

#[test]
fn call_simple_function() {
    let mut s = repl_with_code("def add(a, b): return a + b");
    let result = s
        .call_function(
            "add",
            vec![MontyObject::int(2), MontyObject::int(3)],
            PrintWriter::Stdout,
        )
        .unwrap();
    assert_eq!(result, MontyObject::int(5));
}

#[test]
fn call_function_no_args() {
    let mut s = repl_with_code("def greet(): return 'hello'");
    let result = s.call_function("greet", vec![], PrintWriter::Stdout).unwrap();
    assert_eq!(result, MontyObject::string("hello".to_owned()));
}

#[test]
fn call_function_runs_asyncio_gather() {
    let mut repl = repl_with_code(
        "\
import asyncio
async def double(value):
    return value * 2
async def gather_values():
    return await asyncio.gather(double(1), double(2), double(3))
def run():
    return asyncio.run(gather_values())
",
    );

    let result = repl.call_function("run", vec![], PrintWriter::Stdout).unwrap();
    assert_eq!(
        result,
        MontyObject::list([MontyObject::int(2), MontyObject::int(4), MontyObject::int(6)])
    );
}

#[test]
fn call_function_returns_none() {
    let mut s = repl_with_code("def noop(): pass");
    let result = s.call_function("noop", vec![], PrintWriter::Stdout).unwrap();
    assert_eq!(result, MontyObject::none());
}

#[test]
fn call_function_one_arg() {
    let mut s = repl_with_code("def double(x): return x * 2");
    let result = s
        .call_function("double", vec![MontyObject::int(21)], PrintWriter::Stdout)
        .unwrap();
    assert_eq!(result, MontyObject::int(42));
}

#[test]
fn call_function_string_args() {
    let mut s = repl_with_code("def concat(a, b): return a + b");
    let result = s
        .call_function(
            "concat",
            vec![
                MontyObject::string("hello ".to_owned()),
                MontyObject::string("world".to_owned()),
            ],
            PrintWriter::Stdout,
        )
        .unwrap();
    assert_eq!(result, MontyObject::string("hello world".to_owned()));
}

#[test]
fn call_function_multiple_times() {
    let mut s = repl_with_code("def inc(x): return x + 1");
    for i in 0..5 {
        let result = s
            .call_function("inc", vec![MontyObject::int(i)], PrintWriter::Stdout)
            .unwrap();
        assert_eq!(result, MontyObject::int(i + 1));
    }
}

#[test]
fn call_function_survives_repl_round_trip() {
    let mut repl = repl_with_code("def double(value): return value * 2");
    assert_eq!(
        repl.call_function("double", vec![MontyObject::int(2)], PrintWriter::Stdout)
            .unwrap(),
        MontyObject::int(4)
    );

    let mut repl = round_trip_repl(&repl);
    assert_eq!(
        repl.call_function("double", vec![MontyObject::int(3)], PrintWriter::Stdout)
            .unwrap(),
        MontyObject::int(6)
    );
}

/// A module global first bound by `exec()` inside the called function outlives
/// the call, while the slot that carried the call's arguments stays hidden.
#[test]
fn call_function_keeps_globals_the_call_added() {
    let mut repl = repl_with_code("def define():\n    exec('global added\\nadded = 41')");
    assert_eq!(
        repl.call_function("define", vec![], PrintWriter::Stdout).unwrap(),
        MontyObject::none()
    );
    assert_eq!(feed_run_print(&mut repl, "added + 1").unwrap(), MontyObject::int(42));
    assert_eq!(repl.function_names(), vec!["define"]);
}

#[test]
fn call_function_with_list() {
    let mut s = repl_with_code("def length(lst): return len(lst)");
    let result = s
        .call_function(
            "length",
            vec![MontyObject::list([
                MontyObject::int(1),
                MontyObject::int(2),
                MontyObject::int(3),
            ])],
            PrintWriter::Stdout,
        )
        .unwrap();
    assert_eq!(result, MontyObject::int(3));
}

#[test]
fn call_function_retains_global_state() {
    let mut s = repl_with_code(
        "\
counter = 0
def increment():
    global counter
    counter = counter + 1
    return counter
",
    );
    assert_eq!(
        s.call_function("increment", vec![], PrintWriter::Stdout).unwrap(),
        MontyObject::int(1)
    );
    assert_eq!(
        s.call_function("increment", vec![], PrintWriter::Stdout).unwrap(),
        MontyObject::int(2)
    );
    assert_eq!(
        s.call_function("increment", vec![], PrintWriter::Stdout).unwrap(),
        MontyObject::int(3)
    );
}

#[test]
fn call_function_multiple_functions() {
    let mut s = repl_with_code(
        "\
def add(a, b): return a + b
def mul(a, b): return a * b
",
    );
    assert_eq!(
        s.call_function(
            "add",
            vec![MontyObject::int(3), MontyObject::int(4)],
            PrintWriter::Stdout
        )
        .unwrap(),
        MontyObject::int(7)
    );
    assert_eq!(
        s.call_function(
            "mul",
            vec![MontyObject::int(3), MontyObject::int(4)],
            PrintWriter::Stdout
        )
        .unwrap(),
        MontyObject::int(12)
    );
}

#[test]
fn call_function_calls_other_function() {
    let mut s = repl_with_code(
        "\
def double(x): return x * 2
def quadruple(x): return double(double(x))
",
    );
    let result = s
        .call_function("quadruple", vec![MontyObject::int(5)], PrintWriter::Stdout)
        .unwrap();
    assert_eq!(result, MontyObject::int(20));
}

#[test]
fn call_function_with_defaults() {
    let mut s = repl_with_code("def greet(name, greeting='Hello'): return greeting + ' ' + name");
    let result = s
        .call_function(
            "greet",
            vec![MontyObject::string("world".to_owned())],
            PrintWriter::Stdout,
        )
        .unwrap();
    assert_eq!(result, MontyObject::string("Hello world".to_owned()));
}

#[test]
fn call_closure() {
    let mut s = repl_with_code(
        "\
def make_adder(n):
    def adder(x):
        return x + n
    return adder

add5 = make_adder(5)
",
    );
    let result = s
        .call_function("add5", vec![MontyObject::int(10)], PrintWriter::Stdout)
        .unwrap();
    assert_eq!(result, MontyObject::int(15));
}

#[test]
fn call_nonexistent_function() {
    let mut s = repl_with_code("def foo(): return 1");
    let err = s.call_function("bar", vec![], PrintWriter::Stdout).unwrap_err();
    assert_snapshot!(err, @"NameError: name 'bar' is not defined");
}

#[test]
fn call_conditionally_undefined_functions() {
    let mut s = repl_with_code("if False:\n    def foo(): return 1\n    def len(): return 1");

    let err = s.call_function("foo", vec![], PrintWriter::Stdout).unwrap_err();
    assert_snapshot!(err, @"NameError: name 'foo' is not defined");

    let err = s.call_function("len", vec![], PrintWriter::Stdout).unwrap_err();
    assert_snapshot!(err, @"NameError: name 'len' is not defined");
}

#[test]
fn call_non_callable() {
    let mut s = repl_with_code("x = 42");
    let err = s.call_function("x", vec![], PrintWriter::Stdout).unwrap_err();
    assert_snapshot!(err, @r#"
    Traceback (most recent call last):
      File "<python-input-1>", line 1, in <module>
        x()
        ~~~
    TypeError: 'int' object is not callable
    "#);
}

#[test]
fn call_function_raises_exception() {
    let mut s = repl_with_code("def boom(): raise ValueError('kaboom')");
    let err = s.call_function("boom", vec![], PrintWriter::Stdout).unwrap_err();
    assert_snapshot!(err, @r#"
    Traceback (most recent call last):
      File "<python-input-1>", line 1, in <module>
        boom()
        ~~~~~~
      File "<python-input-0>", line 1, in boom
        def boom(): raise ValueError('kaboom')
    ValueError: kaboom
    "#);
}

#[test]
fn call_function_wrong_arg_count() {
    let mut s = repl_with_code("def add(a, b): return a + b");
    let err = s
        .call_function("add", vec![MontyObject::int(1)], PrintWriter::Stdout)
        .unwrap_err();
    assert_snapshot!(err, @r#"
    Traceback (most recent call last):
      File "<python-input-1>", line 1, in <module>
        add(...)
        ~~~~~~~~
    TypeError: add() missing 1 required positional argument: 'b'
    "#);
}

#[test]
fn function_names() {
    let s = repl_with_code(
        "\
x = 42
def foo(): pass
def bar(): pass
",
    );
    let mut names = s.function_names();
    names.sort_unstable();
    assert_eq!(names, vec!["bar", "foo"]);
}

#[test]
fn function_names_excludes_classes_and_methods() {
    // The helper is deliberately narrower than `is_callable`: plain functions
    // and lambdas count, but classes, namedtuple classes, and bound methods —
    // all callable — must not be surfaced as "functions".
    // Import via the module so the only function-valued global is `foo`/`lam`
    // (a bare `from collections import namedtuple` would surface `namedtuple`
    // itself, which is correctly a function).
    let s = repl_with_code(
        "\
import collections
def foo(): pass
lam = lambda: 1
class Cls:
    def method(self): pass
Point = collections.namedtuple('Point', ['a'])
inst = Cls()
bound = inst.method
x = 42
",
    );
    let mut names = s.function_names();
    names.sort_unstable();
    assert_eq!(names, vec!["foo", "lam"]);
    assert!(s.has_function("foo"));
    assert!(s.has_function("lam"));
    assert!(!s.has_function("Cls")); // a class is callable but not a function
    assert!(!s.has_function("Point")); // a namedtuple class likewise
    assert!(!s.has_function("bound")); // a bound method likewise
    assert!(!s.has_function("inst"));
    assert!(!s.has_function("x"));
}

#[test]
fn has_function() {
    let s = repl_with_code("def my_func(): pass\nx = 10");
    assert!(s.has_function("my_func"));
    assert!(!s.has_function("x")); // not callable
    assert!(!s.has_function("nonexistent"));
}

#[test]
fn call_function_captures_print() {
    let mut s = repl_with_code("def say_hello(name): print('Hello ' + name)");
    let mut output = String::new();
    let result = s
        .call_function(
            "say_hello",
            vec![MontyObject::string("world".to_owned())],
            PrintWriter::collect_string(&mut output),
        )
        .unwrap();
    assert_eq!(result, MontyObject::none());
    assert_eq!(output, "Hello world\n");
}

#[test]
fn call_function_returns_list() {
    let mut s = repl_with_code("def make_list(n): return list(range(n))");
    let result = s
        .call_function("make_list", vec![MontyObject::int(3)], PrintWriter::Stdout)
        .unwrap();
    assert_eq!(
        result,
        MontyObject::list([MontyObject::int(0), MontyObject::int(1), MontyObject::int(2)])
    );
}

#[test]
fn call_function_returns_dict() {
    let mut s = repl_with_code(
        "\
def make_point(x, y):
    return {'x': x, 'y': y}
",
    );
    let result = s
        .call_function(
            "make_point",
            vec![MontyObject::int(1), MontyObject::int(2)],
            PrintWriter::Stdout,
        )
        .unwrap();
    let pairs = result
        .as_ref()
        .pairs()
        .unwrap_or_else(|| panic!("expected dict, got: {result:?}"));
    assert_eq!(pairs.len(), 2);
}

#[test]
fn call_function_many_args() {
    let mut s = repl_with_code("def sum_all(a, b, c, d, e): return a + b + c + d + e");
    let result = s
        .call_function(
            "sum_all",
            vec![
                MontyObject::int(1),
                MontyObject::int(2),
                MontyObject::int(3),
                MontyObject::int(4),
                MontyObject::int(5),
            ],
            PrintWriter::Stdout,
        )
        .unwrap();
    assert_eq!(result, MontyObject::int(15));
}

#[test]
fn call_function_that_calls_undefined_name_fails() {
    let mut s = repl_with_code("def call_missing(): return unknown_func()");
    let err = s
        .call_function("call_missing", vec![], PrintWriter::Stdout)
        .unwrap_err();
    assert_snapshot!(err, @r#"
    Traceback (most recent call last):
      File "<python-input-1>", line 1, in <module>
        call_missing()
        ~~~~~~~~~~~~~~
      File "<python-input-0>", line 1, in call_missing
        def call_missing(): return unknown_func()
                                   ~~~~~~~~~~~~~~
    NotImplementedError: external function 'unknown_func' cannot suspend in this synchronous context
    "#);
}

#[test]
fn call_function_catches_unsupported_os_call() {
    let mut s =
        repl_with_code("def try_open():\n    try:\n        open('/x.txt')\n    except:\n        return 'caught'");
    let result = s.call_function("try_open", vec![], PrintWriter::Stdout).unwrap();
    assert_eq!(result, MontyObject::string("caught".to_owned()));
}

#[test]
fn call_function_with_heap_defaults() {
    let mut s = repl_with_code("def greet(name, greeting='Hi'): return greeting + ' ' + name");
    let result = s
        .call_function(
            "greet",
            vec![MontyObject::string("Alice".to_owned())],
            PrintWriter::Stdout,
        )
        .unwrap();
    assert_eq!(result, MontyObject::string("Hi Alice".to_owned()));
}

#[test]
fn convert_args_single_repr_fails() {
    let mut s = repl_with_code("def identity(x): return x");
    let err = s
        .call_function(
            "identity",
            vec![MontyObject::repr("bad".to_owned())],
            PrintWriter::Stdout,
        )
        .unwrap_err();
    assert_snapshot!(err, @"RuntimeError: invalid argument type: 'Repr' is not a valid input value");
}

#[test]
fn convert_args_two_second_repr_fails() {
    let mut s = repl_with_code("def add(a, b): return a + b");
    let err = s
        .call_function(
            "add",
            vec![MontyObject::int(1), MontyObject::repr("bad".to_owned())],
            PrintWriter::Stdout,
        )
        .unwrap_err();
    assert_snapshot!(err, @"RuntimeError: invalid argument type: 'Repr' is not a valid input value");
}

#[test]
fn convert_args_two_first_repr_fails() {
    let mut s = repl_with_code("def add(a, b): return a + b");
    let err = s
        .call_function(
            "add",
            vec![MontyObject::repr("bad".to_owned()), MontyObject::int(1)],
            PrintWriter::Stdout,
        )
        .unwrap_err();
    assert_snapshot!(err, @"RuntimeError: invalid argument type: 'Repr' is not a valid input value");
}

#[test]
fn convert_args_many_middle_repr_fails() {
    let mut s = repl_with_code("def f(a, b, c, d): return a");
    let err = s
        .call_function(
            "f",
            vec![
                MontyObject::int(1),
                MontyObject::int(2),
                MontyObject::repr("bad".to_owned()),
                MontyObject::int(4),
            ],
            PrintWriter::Stdout,
        )
        .unwrap_err();
    assert_snapshot!(err, @"RuntimeError: invalid argument type: 'Repr' is not a valid input value");
}

#[test]
fn call_builtin_via_session() {
    let mut s = repl_with_code("my_len = len");
    let result = s
        .call_function(
            "my_len",
            vec![MontyObject::list([MontyObject::int(1), MontyObject::int(2)])],
            PrintWriter::Stdout,
        )
        .unwrap();
    assert_eq!(result, MontyObject::int(2));
}

/// The class type object and instance id of a class instance value.
fn split_instance(instance: &MontyObject) -> (MontyObject, MontyUuid) {
    let MontyNode::ClassInstance {
        class_type,
        instance_id,
        ..
    } = unstable::root_node(instance)
    else {
        panic!("expected a ClassInstance, got {instance:?}");
    };
    (unstable::child(instance.as_ref(), *class_type).to_owned(), *instance_id)
}

/// The synthetic call site is `name(*args)`, so keyword arguments are refused
/// rather than silently dropped.
#[test]
fn call_function_rejects_keyword_arguments() {
    let mut s = repl_with_code("def f(a, b=0): return a + b");
    let mut args = CallArgs::new();
    args.push_arg(MontyObject::int(1));
    args.push_kwarg("b", MontyObject::int(2));
    let err = s.call_function("f", args, PrintWriter::Stdout).unwrap_err();
    assert_eq!(
        err.to_string(),
        "TypeError: call_function() takes positional arguments only"
    );
}

#[test]
fn repl_eval_suspends_at_external_call() {
    let (repl, _) = init_repl("");

    // The snippet compiles against the session tables, so an external
    // function is reached exactly as from compiled code.
    let progress = repl
        .feed_start("eval('ext_fn(41) + 1')", vec![], PrintWriter::Stdout)
        .unwrap();
    let call = progress.into_function_call().expect("expected function call");
    assert_eq!(call.function_name, "ext_fn");
    assert_eq!(call.args.args().collect::<Vec<_>>(), vec![MontyObject::int(41)]);

    let progress = call.resume(MontyObject::int(41), PrintWriter::Stdout).unwrap();
    let (mut repl, value) = progress.into_complete().expect("expected completion");
    assert_eq!(value, MontyObject::int(42));

    // What an exec'd snippet defines outlives the feed.
    assert_eq!(
        feed_run_print(&mut repl, "exec('def double(n):\\n    return n * 2')").unwrap(),
        MontyObject::none()
    );
    assert_eq!(feed_run_print(&mut repl, "double(21)").unwrap(), MontyObject::int(42));
}

/// A refused locals snapshot must not retain the function's globals namespace.
#[cfg(feature = "ref-count-return")]
#[test]
fn repl_failed_exec_locals_snapshot_releases_globals() {
    for builtin in ["eval", "exec"] {
        let (mut repl, _) = init_repl("import gc");
        let baseline = repl.heap_entry_count();
        feed_run_print(
            &mut repl,
            &format!("ns = {{}}\nexec('def f(x):\\n    return {builtin}(\"0\")', ns)"),
        )
        .unwrap();

        // Refuse the snapshot dict's first growth, independently of allocator usage.
        *repl.tracker_mut() = ResourceTracker::new(ResourceLimits::default().max_memory(0));
        let error = feed_run_print(&mut repl, "ns['f'](1)").unwrap_err();
        assert_eq!(error.exc_type(), ExcType::MemoryError);
        *repl.tracker_mut() = ResourceTracker::default();

        feed_run_print(&mut repl, "ns = None\ngc.collect()").unwrap();
        assert_eq!(repl.heap_entry_count(), baseline);
    }
}

/// A resource limit hit by a user `__repr__` while a host-driven call's return
/// value is exported fails the call, rather than becoming a repr string.
#[test]
fn repl_call_function_return_export_propagates_memory_error() {
    let (mut repl, _) = init_repl(
        "import functools\nclass R:\n    def __repr__(self):\n        return 'x' * 10_000_000\ndef make():\n    return functools.partial(print, R())",
    );
    *repl.tracker_mut() = ResourceTracker::new(ResourceLimits::default().max_memory(1024 * 1024));
    let error = repl.call_function("make", vec![], PrintWriter::Disabled).unwrap_err();
    assert_eq!(error.exc_type(), ExcType::MemoryError);
    *repl.tracker_mut() = ResourceTracker::default();
    assert_eq!(feed_run_print(&mut repl, "1 + 1").unwrap(), MontyObject::int(2));
}

/// Rejected snippets retain diagnostic locations without committing their source or intern IDs.
#[test]
fn repl_rejected_snippet_locations() {
    let (mut repl, _) = init_repl("pass");
    let mut errors = Vec::new();
    for source in ["\n\ntype Alias = int", "\n\n__name__ = 'changed'"] {
        let error = feed_run_print(&mut repl, &format!("exec({source:?})")).unwrap_err();
        assert_eq!(error.traceback().last().unwrap().start.line, 3);
        errors.push(error.to_string());
        let state = to_value(&repl).unwrap();
        assert_eq!(state["interns"]["eval_sources"].as_array().unwrap().len(), 0);
    }
    assert_snapshot!("rejected_snippet_locations", errors.join("\n\n"));
}

/// Equal displayed filenames retain distinct source locations after loading a session.
#[test]
fn repl_snippet_sources_survive_round_trip() {
    let (repl, _) = init_repl(
        "filename = '<string>'\nexec('def first():\\n    raise ValueError')\nexec('\\n\\ndef second():\\n    raise ValueError')",
    );
    let mut repl = round_trip_repl(&repl);
    assert_eq!(
        feed_run_print(&mut repl, "filename == eval(\"'<string>'\")").unwrap(),
        MontyObject::bool(true)
    );
    let first = feed_run_print(&mut repl, "first()").unwrap_err();
    let second = feed_run_print(&mut repl, "second()").unwrap_err();
    assert_snapshot!("snippet_sources", format!("{first}\n\n{second}"));
}

/// A call started within the host's turn keeps the turn clock running, so
/// `max_turn_duration` bounds the whole turn; a plain resume starts a new turn.
#[test]
fn resume_pending_in_turn_keeps_the_turn_clock() {
    let code = "for _ in range(200_000):\n    pass\na = f()\nb = f()";
    let second_call_turn_time = |in_turn: bool| {
        let repl = MontyRepl::new("repl.py", ResourceTracker::default(), CompileOptions::default());
        let progress = repl.feed_start(code, vec![], PrintWriter::Disabled).unwrap();
        let first = progress.tracker().turn_elapsed();
        let call = progress.into_function_call().expect("expected the first call");
        let progress = if in_turn {
            call.resume_pending_in_turn(PrintWriter::Disabled)
        } else {
            call.resume_pending(PrintWriter::Disabled)
        }
        .unwrap();
        assert!(
            matches!(progress, ReplProgress::FunctionCall(_)),
            "expected the second call"
        );
        let second = progress.tracker().turn_elapsed();
        // ends the suspended snippet so its heap references are released
        let _repl = progress.into_repl();
        (first, second)
    };
    let (first, second) = second_call_turn_time(true);
    assert!(second >= first, "turn clock restarted: {second:?} < {first:?}");
    let (first, second) = second_call_turn_time(false);
    assert!(
        second < first,
        "a new turn should restart the clock: {second:?} >= {first:?}"
    );
}

#[test]
fn list_iterator_survives_dumps() {
    let (repl, _) = init_repl(SUSPENDABLE_ITERATOR);
    let progress = repl.feed_start("list(source)", vec![], PrintWriter::Disabled).unwrap();
    let (_, value) = resume_iteration_events(
        progress,
        [
            ("iter", vec![]),
            ("next", vec![1]),
            ("next", vec![2]),
            ("next", vec![3]),
            ("next", vec![4]),
        ],
    );
    assert_eq!(value, MontyObject::list([1, 2, 3].into_iter().map(MontyObject::int)));
}

#[test]
fn tuple_iterator_survives_dumps() {
    let (repl, _) = init_repl(SUSPENDABLE_ITERATOR);
    let progress = repl.feed_start("tuple(source)", vec![], PrintWriter::Disabled).unwrap();
    let (_, value) = resume_iteration_events(
        progress,
        [
            ("iter", vec![]),
            ("next", vec![1]),
            ("next", vec![2]),
            ("next", vec![3]),
            ("next", vec![4]),
        ],
    );
    assert_eq!(value, MontyObject::tuple([1, 2, 3].into_iter().map(MontyObject::int)));
}

#[test]
fn collection_constructors_survive_dumps() {
    for (expression, expected) in [
        ("set(source)", "{1, 2, 3}"),
        ("frozenset(source)", "frozenset({1, 2, 3})"),
        ("bytes(source)", r"b'\x01\x02\x03'"),
        ("collections.deque(source, 2)", "collections.deque([2, 3], 2)"),
        ("collections.Counter(source)", "{1: 1, 2: 1, 3: 1}"),
        ("dict((str(x), x) for x in source)", "{'1': 1, '2': 2, '3': 3}"),
        (
            "collections.defaultdict(int, ((str(x), x) for x in source))",
            "{'1': 1, '2': 2, '3': 3}",
        ),
    ] {
        let setup = format!("import collections\n{SUSPENDABLE_ITERATOR}");
        let (repl, _) = init_repl(&setup);
        let progress = repl
            .feed_start(
                &format!("result = {expression}\nassert result == {expected}, result"),
                vec![],
                PrintWriter::Disabled,
            )
            .unwrap();
        resume_iteration_events(
            progress,
            [
                ("iter", vec![]),
                ("next", vec![1]),
                ("next", vec![2]),
                ("next", vec![3]),
                ("next", vec![4]),
            ],
        );
    }
}

#[test]
fn native_iterable_sources_need_no_collection_frame() {
    let (mut repl, _) = init_repl(
        r"
import collections
import io
import itertools
mapping = {'a': 1, 'b': 2}
assert collections.Counter(collections.Counter(a=3))['a'] == 3
assert collections.Counter(collections.defaultdict(int, a=3))['a'] == 3
sources = [
    collections.Counter(mapping),
    collections.defaultdict(int, mapping),
    mapping.keys(),
    mapping.values(),
    mapping.items(),
    io.StringIO('a\nb\n'),
    io.BytesIO(b'a\nb\n'),
    itertools.combinations('abc', 2),
    itertools.combinations_with_replacement('ab', 2),
    itertools.permutations('abc', 2),
    itertools.product('ab', repeat=2),
]
",
    );
    assert_eq!(
        feed_run_print(&mut repl, "[len(list(source)) for source in sources]").unwrap(),
        MontyObject::list([2, 2, 2, 2, 2, 2, 2, 3, 3, 6, 4].into_iter().map(MontyObject::int))
    );
    assert_eq!(
        to_value(&repl).unwrap()["interns"]["frozen_functions"],
        serde_json::json!({})
    );
}
