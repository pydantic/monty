use insta::assert_snapshot;
use monty::MontyRun;
#[cfg(not(feature = "memory-model-checks"))]
use monty::{Dump, MontyRepl, ReplProgress, Session, SessionRef, dump};
use monty_types::{CompileOptions, ExcType};
#[cfg(not(feature = "memory-model-checks"))]
use monty_types::{ExtFunctionResult, MontyObject, PrintWriter, ResourceTracker};

#[test]
fn attribute_lookup_precedes_arguments() {
    let mut run = MontyRun::new(
        include_str!("../test_cases/call__attribute_order.py").to_owned(),
        "test.py",
        vec![],
        CompileOptions::default(),
    )
    .unwrap();
    run.run_no_limits(vec![]).unwrap();
}

/// Monty exposes chain.from_iterable on the class only. Its table entry must not bypass instance lookup.
#[test]
fn class_only_attribute_fails_before_arguments() {
    let mut run = MontyRun::new(
        "from itertools import chain\nchain().from_iterable(1 / 0)".to_owned(),
        "test.py",
        vec![],
        CompileOptions::default(),
    )
    .unwrap();
    let error = run.run_no_limits(vec![]).unwrap_err();
    assert_eq!(error.exc_type(), ExcType::AttributeError);
    assert_snapshot!(error.message().unwrap(), @"'itertools.chain' object has no attribute 'from_iterable'");
}

#[test]
#[cfg(not(feature = "memory-model-checks"))]
fn prepared_call_survives_suspension_in_getter_or_argument() {
    for (setup, expression, expected, check) in [
        (
            "class C:\n def method(self, value): return value + 1\nx = C()",
            "x.method(host_call())",
            MontyObject::int(5),
            "assert x.method(1) == 2",
        ),
        (
            "events = []\nclass C:\n @property\n def callback(self):\n  host_call()\n  events.append('getter')\n  return lambda x: 8",
            "C().callback(events.append('argument'))",
            MontyObject::int(8),
            "assert events == ['getter', 'argument']",
        ),
        (
            "xs = []",
            "xs.append(host_call())",
            MontyObject::none(),
            "assert xs == [4]",
        ),
        (
            "xs = [4, 4]",
            "xs.append(xs.count(host_call()))",
            MontyObject::none(),
            "assert xs == [4, 4, 2]",
        ),
    ] {
        let mut repl = MontyRepl::new("test.py", ResourceTracker::default(), CompileOptions::default());
        repl.feed_run(setup, vec![], PrintWriter::Disabled).unwrap();
        let progress = repl.feed_start(expression, vec![], PrintWriter::Disabled).unwrap();
        let bytes = dump("test.py", None, &[], SessionRef::Suspended(&progress)).unwrap();
        let Session::Suspended(progress) = Dump::load(&bytes).unwrap().state else {
            panic!("expected suspended argument call");
        };
        let ReplProgress::FunctionCall(call) = *progress else {
            panic!("expected function call");
        };
        let ReplProgress::Complete {
            repl: mut restored,
            value,
        } = call
            .resume(ExtFunctionResult::Return(MontyObject::int(4)), PrintWriter::Disabled)
            .unwrap()
        else {
            panic!("expected completion");
        };
        assert_eq!(value, expected);
        restored.feed_run(check, vec![], PrintWriter::Disabled).unwrap();
    }
}

#[test]
#[cfg(feature = "ref-count-return")]
fn method_preparation_does_not_allocate_per_call() {
    let allocations = |setup: &str, body: &str, iterations: usize| {
        let source = format!("{setup}\nfor _ in range({iterations}):\n {body}");
        let output = MontyRun::new(source, "test.py", vec![], CompileOptions::default())
            .unwrap()
            .run_ref_counts(vec![])
            .unwrap();
        assert!(output.unreachable.is_empty(), "{:?}", output.unreachable);
        output.allocations_since_gc
    };
    for (setup, body) in [
        ("xs = []", "xs.append(1)\n xs.pop()"),
        ("class C:\n def method(self, x): return x\nc = C()", "c.method(1)"),
    ] {
        assert_eq!(allocations(setup, body, 1), allocations(setup, body, 50), "{body}");
    }
}
