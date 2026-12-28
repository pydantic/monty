//! Suspendable truth and length protocols, including bytecode consumers and saved continuations.

use insta::assert_snapshot;
use monty::{Dump, MontyRepl, ReplProgress, Session, SessionRef, dump};
use monty_types::{
    AssertMessageAnnotations, CompileOptions, ExcType, ExtFunctionResult, MontyException, MontyObject, PrintWriter,
    ResourceLimits, ResourceTracker,
};

/// Hooks count invocations so replaying a truth test after a suspension is observable.
const SETUP: &str = r"
class Truth:
    def __init__(self):
        self.calls = 0
    def __bool__(self):
        self.calls += 1
        return ext_fn('bool')
    def __len__(self):
        raise ValueError('must not fall back from __bool__')

class Index:
    def __index__(self):
        return ext_fn('index')

class Sized:
    def __init__(self):
        self.calls = 0
    def __len__(self):
        self.calls += 1
        ext_fn('len')
        return Index()

class Equal:
    def __eq__(self, other):
        return truth
    def __repr__(self):
        return 'equal'

class Container:
    def __contains__(self, item):
        return truth

class Manager:
    def __enter__(self):
        return self
    def __exit__(self, typ, value, tb):
        return truth

truth = Truth()
sized = Sized()
";

/// Direct calls and every bytecode truth consumer retain their state across dumps.
#[test]
fn truth_consumers_suspend_exactly_once() {
    for (code, answer) in [
        ("assert bool(truth) is True", true),
        ("convert = bool\nassert convert(truth) is False", false),
        ("if truth:\n    result = 42\nassert result == 42", true),
        ("result = 42 if truth else 0\nassert result == 0", false),
        ("assert (not truth) is True", false),
        ("if truth and True:\n    raise ValueError('must not enter')", false),
        ("assert truth or False, 'must not fail'", true),
        ("if Equal() == 1 == 2:\n    raise ValueError('must not enter')", false),
        ("result = truth or []\nassert result is truth", true),
        ("result = truth and []\nassert result is truth", false),
        ("result = truth or [42]\nassert result == [42]", false),
        ("result = truth and [42]\nassert result == [42]", true),
        ("while truth:\n    raise ValueError('must not enter')", false),
        ("assert truth", true),
        ("assert truth, 'message must not run'", true),
        ("assert Equal() == 1, 'comparison detail'", true),
        ("assert (Equal() != 1) is True", false),
        ("assert (1 != Equal()) is True", false),
        (
            "class Ordered:\n    def __lt__(self, other):\n        return truth\nassert Ordered() < 1",
            true,
        ),
        ("result = Equal() == 1 == 2\nassert result is truth", false),
        ("assert (1 in Container()) is True", true),
        ("assert (1 not in Container()) is True", false),
        ("with Manager():\n    raise ValueError('suppressed')", true),
        (
            "match 1:\n    case value if truth:\n        result = value\n    case _:\n        result = 0\nassert result == 1",
            true,
        ),
        ("assert [value for value in [42] if truth] == [42]", true),
    ] {
        for annotations in [AssertMessageAnnotations::default(), AssertMessageAnnotations::Off] {
            let code = format!("{SETUP}\n{code}\nassert truth.calls == 1\n42");
            let result = complete_calls(
                start(
                    &code,
                    CompileOptions {
                        assert_message_annotations: annotations,
                        ..CompileOptions::default()
                    },
                ),
                [("bool", MontyObject::bool(answer))],
            )
            .unwrap();
            assert_eq!(result, MontyObject::int(42), "{code}");
        }
    }
}

/// Both length stages can suspend, including when length supplies a truthiness fallback.
#[test]
fn length_and_index_suspend() {
    for code in [
        "assert len(sized) == 2",
        "assert bool(sized) is True",
        "result = sized or None\nassert result is sized",
    ] {
        let code = format!("{SETUP}\n{code}\nassert sized.calls == 1\n42");
        let result = complete_calls(
            start(&code, CompileOptions::default()),
            [("len", MontyObject::none()), ("index", MontyObject::int(2))],
        )
        .unwrap();
        assert_eq!(result, MontyObject::int(42));
    }
}

#[test]
fn only_suspended_binding_errors_trigger_length_fallback() {
    let code = "\
class Fallback:
    @property
    def __bool__(self):
        ext_fn('lookup')
        raise AttributeError('lookup failed')

    def __len__(self):
        return ext_fn('length')

class FailedCall(Fallback):
    def __bool__(self):
        ext_fn('body')
        raise AttributeError('body failed')

try:
    bool(FailedCall())
    raise AssertionError('expected AttributeError')
except AttributeError as exc:
    assert str(exc) == 'body failed'

bool(Fallback())";
    let result = complete_calls(
        start(code, CompileOptions::default()),
        [
            ("body", MontyObject::none()),
            ("lookup", MontyObject::none()),
            ("length", MontyObject::int(0)),
        ],
    )
    .unwrap();
    assert_eq!(result, MontyObject::bool(false));
}

/// Invalid returns are checked after resume, without leaking internal frames into tracebacks.
#[test]
fn resumed_hook_results_are_validated() {
    let mut errors = Vec::new();
    for (slot, expression, result) in [
        ("__bool__", "bool(obj)", MontyObject::int(1)),
        ("__len__", "len(obj)", MontyObject::int(-1)),
        ("__len__", "len(obj)", MontyObject::string("bad")),
    ] {
        let code = format!(
            "class Subject:\n    def {slot}(self):\n        return ext_fn('result')\nobj = Subject()\n{expression}"
        );
        let error = complete_calls(start(&code, CompileOptions::default()), [("result", result)]).unwrap_err();
        errors.push(error.to_string());
    }
    let error = complete_calls(
        start(&format!("{SETUP}\nlen(sized)"), CompileOptions::default()),
        [("len", MontyObject::none()), ("index", MontyObject::string("bad"))],
    )
    .unwrap_err();
    assert_eq!(error.exc_type(), ExcType::TypeError);
    assert_snapshot!(error.message().unwrap(), @"Index.__index__() must return an int, not str");
    for (value, expected) in [
        ("-(2**100)", "__len__() should return >= 0"),
        ("2**100", "cannot fit 'int' into an index-sized integer"),
    ] {
        let code = format!(
            "{SETUP}\nclass LargeIndex:\n    def __index__(self):\n        ext_fn('index')\n        return {value}\nIndex = LargeIndex\ntry:\n    len(sized)\nexcept (ValueError, OverflowError) as exc:\n    message = str(exc)\nmessage"
        );
        let result = complete_calls(
            start(&code, CompileOptions::default()),
            [("len", MontyObject::none()), ("index", MontyObject::none())],
        )
        .unwrap();
        assert_eq!(result, MontyObject::string(expected));
    }
    assert_snapshot!(errors.join("\n\n"), @r#"
    Traceback (most recent call last):
      File "<python-input-0>", line 5, in <module>
        bool(obj)
        ~~~~~~~~~
    TypeError: Subject.__bool__() must return a bool, not int

    Traceback (most recent call last):
      File "<python-input-0>", line 5, in <module>
        len(obj)
        ~~~~~~~~
    ValueError: __len__() should return >= 0

    Traceback (most recent call last):
      File "<python-input-0>", line 5, in <module>
        len(obj)
        ~~~~~~~~
    TypeError: 'str' object cannot be interpreted as an integer
    "#);
}

/// Failed assertions retain their operands and evaluate an explicit message only after resumption.
#[test]
fn assertion_failure_after_suspension() {
    let code = format!("{SETUP}\nassert Equal() == 1, ext_fn('message')");
    let error = complete_calls(
        start(&code, CompileOptions::default()),
        [
            ("bool", MontyObject::bool(false)),
            ("message", MontyObject::string("failed")),
        ],
    )
    .unwrap_err();
    assert_eq!(error.exc_type(), ExcType::AssertionError);
    assert_snapshot!(error.message().unwrap(), @"
    failed
    assert equal == 1
    ");
    // A stable repr avoids identity addresses in the introspected detail.
    let code = "class Subject:\n    def __bool__(self):\n        return ext_fn('bool')\n    def __repr__(self):\n        return 'subject'\nassert Subject()";
    let error = complete_calls(
        start(code, CompileOptions::default()),
        [("bool", MontyObject::bool(false))],
    )
    .unwrap_err();
    assert_snapshot!(error.to_string(), @r#"
    Traceback (most recent call last):
      File "<python-input-0>", line 6, in <module>
        assert Subject()
    AssertionError: assert subject
    "#);
}

/// Host errors unwind through hidden wrappers into the original Python handler, without replay.
#[test]
fn host_errors_during_truth_testing_are_catchable() {
    for expression in ["len(sized)", "truth or 42", "Equal() != 1"] {
        let code = format!("{SETUP}\ntry:\n    {expression}\nexcept ValueError as exc:\n    result = str(exc)\nresult");
        let progress = restore(start(&code, CompileOptions::default()));
        let ReplProgress::FunctionCall(call) = progress else {
            panic!("expected a hook suspension")
        };
        let progress = call
            .resume(
                ExtFunctionResult::Error(MontyException::new(ExcType::ValueError, Some("host failed".to_owned()))),
                PrintWriter::Disabled,
            )
            .unwrap();
        assert_eq!(progress.into_complete().unwrap().1, MontyObject::string("host failed"));
    }
}

/// OS calls use the same continuation as external functions, without granting host filesystem access.
#[test]
fn truth_hooks_suspend_for_os_calls() {
    let progress = restore(start(
        "from pathlib import Path
class Subject:
    def __len__(self):
        return 2 if Path('/sandbox').exists() else 0
len(Subject())",
        CompileOptions::default(),
    ));
    let ReplProgress::OsCall(call) = progress else {
        panic!("expected a sandbox OS call")
    };
    let progress = call.resume(MontyObject::bool(true), PrintWriter::Disabled).unwrap();
    assert_eq!(progress.into_complete().unwrap().1, MontyObject::int(2));
}

/// Saved frozen frames do not consume the user recursion budget.
#[test]
fn truth_wrappers_preserve_recursion_budget() {
    let code = "class Subject:\n    def __init__(self, n):\n        self.n = n\n    def __bool__(self):\n        if self.n:\n            return bool(Subject(self.n - 1))\n        return ext_fn('bool')\nbool(Subject(2))";
    let repl = MontyRepl::new(
        "truth.py",
        ResourceTracker::new(ResourceLimits::default().max_recursion_depth(4)),
        CompileOptions::default(),
    );
    let progress = repl
        .feed_start(
            code,
            vec![("ext_fn".to_owned(), MontyObject::function("ext_fn", None))],
            PrintWriter::Disabled,
        )
        .unwrap();
    assert_eq!(
        complete_calls(progress, [("bool", MontyObject::bool(true))]).unwrap(),
        MontyObject::bool(true)
    );
}

/// Starts with an explicitly granted host function; every other dependency stays sandbox-local.
fn start(code: &str, options: CompileOptions) -> ReplProgress {
    MontyRepl::new("truth.py", ResourceTracker::default(), options)
        .feed_start(
            code,
            vec![("ext_fn".to_owned(), MontyObject::function("ext_fn", None))],
            PrintWriter::Disabled,
        )
        .unwrap()
}

/// Round-trips the entire suspended stack, including internal validation frames.
fn restore(progress: ReplProgress) -> ReplProgress {
    let bytes = dump("truth.py", None, &[], SessionRef::Suspended(&progress)).unwrap();
    drop(progress.into_repl());
    let Session::Suspended(restored) = Dump::load(&bytes).unwrap().state else {
        panic!("expected a suspended dump")
    };
    *restored
}

/// Answers exactly the requested calls, restoring before each answer to exercise both validation stages.
fn complete_calls(
    mut progress: ReplProgress,
    answers: impl IntoIterator<Item = (&'static str, MontyObject)>,
) -> Result<MontyObject, MontyException> {
    for (stage, answer) in answers {
        progress = restore(progress);
        let ReplProgress::FunctionCall(call) = progress else {
            panic!("expected {stage} call, got {progress:?}")
        };
        assert_eq!(call.function_name, "ext_fn");
        assert_eq!(call.args.args().collect::<Vec<_>>(), vec![MontyObject::string(stage)]);
        progress = call
            .resume(answer, PrintWriter::Disabled)
            .map_err(|error| error.error)?;
    }
    Ok(progress
        .into_complete()
        .expect("expected completion, not another truth test")
        .1)
}
