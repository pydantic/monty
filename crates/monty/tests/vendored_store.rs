//! Integration tests for precompiled vendored stdlib modules (`VendoredStore`).

use std::thread;

use monty::{Dump, MontyRepl, MontyRun, ReplProgress, Session, SessionRef, dump};
use monty_types::{
    CompileOptions, ExcType, ExtFunctionResult, MontyException, MontyObject, NameLookupResult, PrintWriter,
    ResourceTracker,
};

fn run(code: &str) -> MontyObject {
    let mut runner = MontyRun::new(code.to_owned(), "test.py", vec![], CompileOptions::default()).unwrap();
    runner.run_no_limits(vec![]).unwrap()
}

fn new_repl() -> MontyRepl {
    MontyRepl::new("repl.py", ResourceTracker::default(), CompileOptions::default())
}

fn feed_ok(repl: MontyRepl, code: &str) -> (MontyRepl, MontyObject) {
    match repl.feed_start(code, Vec::<(String, MontyObject)>::new(), PrintWriter::Stdout) {
        Ok(ReplProgress::Complete { repl, value }) => (repl, value),
        Ok(other) => panic!("expected Complete, got {other:?}"),
        Err(err) => panic!("unexpected error: {err:?}"),
    }
}

#[test]
fn cross_space_string_equality_and_kwargs() {
    let code = r#"
import io
import keyword
import operator
import textwrap
import difflib

# Cross-space equality, membership, hashing, dict lookup
assert "StringIO" in io.__all__
assert "def" in keyword.kwlist
assert operator.add.__name__ == "add"
assert operator.add.__name__ != "sub"
assert hash(operator.add.__name__) == hash("add")
d = {operator.add.__name__: 42}
assert d["add"] == 42

# Keyword arguments into vendored functions (exact and general binder paths)
wrapped = textwrap.wrap("a b c d", width=3)
assert wrapped == ["a b", "c d"], wrapped
matches = difflib.get_close_matches("ape", ["apple", "peach"], n=1, cutoff=0.5)
assert matches == ["apple"], matches

# Non-ASCII vendored string indexing
import html.entities
assert html.entities.html5["euro;"][0] == "€"

True
"#;
    assert_eq!(run(code), MontyObject::bool(true));
}

#[test]
fn non_ascii_vendored_indexing_with_default_tracker() {
    let code = r#"
import html.entities
html.entities.html5["euro;"][0]
"#;
    let mut runner = MontyRun::new(code.to_owned(), "test.py", vec![], CompileOptions::default()).unwrap();
    let result = runner
        .run(vec![], ResourceTracker::default(), PrintWriter::Stdout)
        .unwrap();
    assert_eq!(result, MontyObject::string("€"));
}

#[test]
fn repeated_monty_run_reuses_vendored_modules() {
    let code = r#"
import io
import operator
import textwrap
textwrap.dedent("  hi\n  there")
"#;
    let mut runner = MontyRun::new(code.to_owned(), "test.py", vec![], CompileOptions::default()).unwrap();
    for _ in 0..200 {
        let result = runner.run_no_limits(vec![]).unwrap();
        assert_eq!(result, MontyObject::string("hi\nthere"));
    }
}

#[test]
fn concurrent_vendored_imports_across_threads() {
    let snippets = [
        "import difflib; difflib.get_close_matches('ape', ['apple', 'peach'], n=1)",
        "import html.parser; p = html.parser.HTMLParser(); p.feed('<b>x</b>'); True",
        "import textwrap; textwrap.wrap('a b c', width=3)",
        "import io; io.StringIO('ok').getvalue()",
        "import operator; operator.add(2, 3)",
        "import heapq; heapq.nsmallest(2, [3, 1, 2])",
    ];
    thread::scope(|scope| {
        let handles: Vec<_> = (0..6)
            .map(|i| {
                let code = snippets[i % snippets.len()];
                scope.spawn(move || {
                    for _ in 0..5 {
                        let _ = run(code);
                    }
                })
            })
            .collect();
        for h in handles {
            h.join().unwrap();
        }
    });
}

#[test]
fn vendored_traceback_and_cached_module_source() {
    let code = r#"
import textwrap
textwrap.wrap("abc", width=0)
"#;
    let mut runner = MontyRun::new(code.to_owned(), "main.py", vec![], CompileOptions::default()).unwrap();
    let err = runner.run_no_limits(vec![]).unwrap_err();
    let rendered = err.to_string();
    assert!(
        rendered.contains("<stdlib>/textwrap.py"),
        "expected <stdlib>/textwrap.py in traceback, got:\n{rendered}"
    );

    let (repl, _) = feed_ok(new_repl(), "import io");
    assert!(repl.is_file_module_cached("io"));
    let (path, source) = repl.cached_module_source("io").expect("io source cached");
    assert_eq!(path, "<stdlib>/io.py");
    assert_ne!(source, "");
    let (_, val) = feed_ok(repl, "io.StringIO('x').getvalue()");
    assert_eq!(val, MontyObject::string("x"));
}

#[test]
fn idle_dump_restore_and_post_restore_vendored_import() {
    let (repl, _) = feed_ok(
        new_repl(),
        "import io\nimport difflib\nimport quopri\nimport html.parser",
    );
    let bytes = dump("repl.py", None, &[], SessionRef::Idle(&repl)).unwrap();
    let Session::Idle(repl) = Dump::load(&bytes).unwrap().state else {
        panic!("expected idle session after load");
    };

    // Existing captured vendored modules still work.
    let (repl, val) = feed_ok(*repl, "difflib.get_close_matches('ape', ['apple', 'peach'], n=1)");
    assert_eq!(val, MontyObject::list(vec![MontyObject::string("apple")]));

    // Importing a new vendored module after restore uses the session-local fallback cleanly.
    let (repl, val) = feed_ok(repl, "import textwrap\ntextwrap.wrap('a b c', width=3)");
    assert_eq!(
        val,
        MontyObject::list(vec![MontyObject::string("a b"), MontyObject::string("c")])
    );

    // Re-dumping preserves both captured and newly imported vendored modules.
    let bytes2 = dump("repl.py", None, &[], SessionRef::Idle(&repl)).unwrap();
    let Session::Idle(repl2) = Dump::load(&bytes2).unwrap().state else {
        panic!("expected idle session after second load");
    };
    let (_, val) = feed_ok(*repl2, "textwrap.dedent('  z')");
    assert_eq!(val, MontyObject::string("z"));
}

#[test]
fn suspended_dump_restore_mid_vendored_frame() {
    let code = r#"
import difflib
sm = difflib.SequenceMatcher(isjunk=ext_isjunk, a="abc", b="abx")
round(sm.ratio(), 2)
"#;
    let mut progress = new_repl().feed_start(code, Vec::<(String, MontyObject)>::new(), PrintWriter::Stdout);
    let call = loop {
        match progress {
            Ok(ReplProgress::NameLookup(lookup)) if lookup.name == "ext_isjunk" => {
                progress = lookup.resume(
                    NameLookupResult::Value(MontyObject::function("ext_isjunk", None)),
                    PrintWriter::Stdout,
                );
            }
            Ok(ReplProgress::FunctionCall(call)) => break call,
            other => panic!("unexpected progress: {other:?}"),
        }
    };
    assert_eq!(call.function_name, "ext_isjunk");

    // Dump while suspended inside difflib.SequenceMatcher!
    let suspended = ReplProgress::FunctionCall(call);
    let bytes = dump("main.py", None, &[], SessionRef::Suspended(&suspended)).unwrap();
    // Cleanly abort the original suspended progress so ref-count-panic sees no leaked HeapId.
    if let ReplProgress::FunctionCall(orig) = suspended {
        let _ = orig.abort(
            MontyException::new(ExcType::RuntimeError, Some("discarded after dump".to_owned())),
            PrintWriter::Stdout,
        );
    }
    let Session::Suspended(loaded) = Dump::load(&bytes).unwrap().state else {
        panic!("expected suspended FunctionCall after load");
    };
    let ReplProgress::FunctionCall(mut call) = *loaded else {
        panic!("expected suspended FunctionCall after load");
    };

    let final_val = loop {
        match call.resume(ExtFunctionResult::Return(MontyObject::bool(false)), PrintWriter::Stdout) {
            Ok(ReplProgress::FunctionCall(next)) => call = next,
            Ok(ReplProgress::Complete { value, .. }) => break value,
            Ok(other) => panic!("unexpected progress: {other:?}"),
            Err(err) => panic!("unexpected error after restore: {err:?}"),
        }
    };
    assert_eq!(final_val, MontyObject::float(0.67));
}

#[test]
fn lazy_imports_of_vendored_modules() {
    let code = r#"
lazy import io
lazy from html import parser
s = io.StringIO("hi")
p = parser.HTMLParser()
(s.getvalue(), p.__class__.__name__)
"#;
    assert_eq!(
        run(code),
        MontyObject::tuple(vec![MontyObject::string("hi"), MontyObject::string("HTMLParser")])
    );
}
