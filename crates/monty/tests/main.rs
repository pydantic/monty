use std::mem;

use insta::assert_snapshot;
use monty::{Dump, MontyRun, RunProgress, Session, SessionRef, dump};
use monty_types::{
    CompileOptions, ExcType, ExtFunctionResult, MontyException, MontyObject, MontyUuid, PrintWriter, ResourceLimits,
    ResourceTracker,
    unstable::{self, ClassEq, ClassHash, MontyNode},
};

/// Test we can reuse exec without borrow checker issues.
#[test]
fn repeat_exec() {
    let mut ex = MontyRun::new("1 + 2".to_owned(), "test.py", vec![], CompileOptions::default()).unwrap();

    let r = ex.run_no_limits(vec![]).unwrap();
    let int_value: i64 = r.as_ref().try_into().unwrap();
    assert_eq!(int_value, 3);

    let r = ex.run_no_limits(vec![]).unwrap();
    let int_value: i64 = r.as_ref().try_into().unwrap();
    assert_eq!(int_value, 3);
}

/// Shared module code must remain usable as clones independently append runtime functions and literals.
#[test]
fn cloned_runners_compile_independently() {
    let mut runner = MontyRun::new(
        "exec(source)\nresult()".to_owned(),
        "test.py",
        vec!["source".to_owned()],
        CompileOptions::default(),
    )
    .unwrap();
    for _ in 0..2 {
        let mut cloned = runner.clone();
        for (runner, text) in [(&mut runner, "original"), (&mut cloned, "cloned")] {
            let source = format!("def result():\n    return {text:?}");
            assert_eq!(
                runner.run_no_limits(vec![MontyObject::string(source)]).unwrap(),
                MontyObject::string(text.to_owned())
            );
        }
    }
}

#[test]
fn test_get_interned_string() {
    let mut ex = MontyRun::new("'foobar'".to_owned(), "test.py", vec![], CompileOptions::default()).unwrap();

    let r = ex.run_no_limits(vec![]).unwrap();
    let int_value: String = r.as_ref().try_into().unwrap();
    assert_eq!(int_value, "foobar");

    let r = ex.run_no_limits(vec![]).unwrap();
    let int_value: String = r.as_ref().try_into().unwrap();
    assert_eq!(int_value, "foobar");
}

#[test]
fn memory_io_truncate_uses_index_sized_range() {
    for code in [
        "from io import BytesIO\nBytesIO(b'x').truncate(2**31)",
        "from io import StringIO\nStringIO('x').truncate(2**31)",
    ] {
        let mut runner = MontyRun::new(code.to_owned(), "test.py", vec![], CompileOptions::default()).unwrap();
        let result = runner.run_no_limits(vec![]);
        if isize::BITS == 32 {
            let error = result.unwrap_err();
            assert_eq!(error.exc_type(), ExcType::OverflowError);
            assert_eq!(error.message(), Some("cannot fit 'int' into an index-sized integer"));
        } else {
            assert_eq!(result.unwrap(), MontyObject::int(1 << 31));
        }
    }
}

/// Replacement fields are synchronous, so an OS-backed attribute cannot yield
/// to the host and must fail before the call escapes the formatter.
#[test]
fn str_format_os_attribute_reports_suspension_limit() {
    let mut ex = MontyRun::new(
        "import os\n'{0.environ}'.format(os)".to_owned(),
        "test.py",
        vec![],
        CompileOptions::default(),
    )
    .unwrap();

    let err = ex.run_no_limits(vec![]).unwrap_err();
    assert_eq!(err.exc_type(), ExcType::NotImplementedError);
    assert_eq!(err.message(), Some("str.format attribute access cannot suspend"));
}

/// Test that calling a method on a host class instance in standard execution
/// mode (without iter/external function support) returns a NotImplementedError.
/// This exercises the `FrameExit::MethodCall` path in `frame_exit_to_object`.
#[test]
fn class_instance_method_call_in_standard_mode_errors() {
    let point = MontyObject::class_instance(
        MontyObject::class_type("Point".to_string(), MontyUuid::from_u128(1), true, true, []),
        MontyUuid::from_u128(2),
        vec![
            (MontyObject::string("x".to_string()), MontyObject::int(1)),
            (MontyObject::string("y".to_string()), MontyObject::int(2)),
        ],
    );

    let mut ex = MontyRun::new(
        "point.sum()".to_owned(),
        "test.py",
        vec!["point".to_string()],
        CompileOptions::default(),
    )
    .unwrap();

    let err = ex.run_no_limits(vec![point]).unwrap_err();
    let msg = err.to_string();
    assert!(
        msg.contains("Method call 'sum' not implemented with standard execution"),
        "Expected NotImplementedError for method call, got: {msg}"
    );
}

/// Multiline traceback previews dedent by the common leading-whitespace
/// *prefix* of the displayed lines; with mixed tab/space indentation there is
/// no common prefix, so lines keep their original indentation (matching
/// CPython) rather than having unrelated whitespace blindly stripped. Kept as
/// a Rust-side test because CPython adds caret anchors to the `in C` frame
/// that Monty omits, so the comparative test-case suite cannot cover it.
#[test]
fn multiline_preview_mixed_indentation_not_dedented() {
    let code = "if True:\n    class C:\n        x = (1 /\n\t0)";
    let mut ex = MontyRun::new(code.to_owned(), "test.py", vec![], CompileOptions::default()).unwrap();
    let err = ex.run_no_limits(vec![]).unwrap_err();
    assert_eq!(
        err.to_string(),
        "Traceback (most recent call last):\n  File \"test.py\", line 2, in <module>\n        class C:\n            x = (1 /\n    \t0)\n  File \"test.py\", line 3, in C\n            x = (1 /\n    \t0)\nZeroDivisionError: division by zero"
    );
}

/// A class whose `__init__` is bound to an external function cannot suspend:
/// non-plain-function `__init__` runs synchronously via `evaluate_function`,
/// which cannot yield to the host, so the call raises `NotImplementedError`
/// (documented in `limitations/classes.md`). Kept as a Rust-side test because
/// on CPython the external is a real function and construction would succeed,
/// so the comparative test-case suite cannot cover it.
#[test]
fn external_function_as_init_raises_not_implemented() {
    let code = "class Foo:\n    __init__ = ext_fn\n\nFoo()";
    let mut ex = MontyRun::new(
        code.to_owned(),
        "test.py",
        vec!["ext_fn".to_owned()],
        CompileOptions::default(),
    )
    .unwrap();
    let err = ex
        .run_no_limits(vec![MontyObject::function("ext_fn".to_owned(), None)])
        .unwrap_err();
    assert_snapshot!(err, @r#"
    Traceback (most recent call last):
      File "test.py", line 4, in <module>
        Foo()
        ~~~~~
    NotImplementedError: external function 'ext_fn' cannot suspend in this synchronous context
    "#);
}

#[test]
fn mismatched_progress_accessor_discards_the_suspended_stack() {
    let runner = MontyRun::new(
        "([1], ext_fn())".to_owned(),
        "test.py",
        vec!["ext_fn".to_owned()],
        CompileOptions::default(),
    )
    .unwrap();
    let progress = runner
        .start(
            vec![MontyObject::function("ext_fn".to_owned(), None)],
            ResourceTracker::default(),
            PrintWriter::Stdout,
        )
        .unwrap();
    assert!(matches!(progress, RunProgress::FunctionCall(_)));
    assert!(progress.into_complete().is_none());
}

/// `functools.reduce` runs its callback from a frozen Python frame, allowing
/// every reduction step to suspend and round-trip through a VM snapshot.
#[test]
fn external_function_in_reduce_suspends() {
    let code = "import functools\n\nfunctools.reduce(ext_fn, [1, 2, 3])";
    let runner = MontyRun::new(
        code.to_owned(),
        "test.py",
        vec!["ext_fn".to_owned()],
        CompileOptions::default(),
    )
    .unwrap();
    let progress = runner
        .start(
            vec![MontyObject::function("ext_fn".to_owned(), None)],
            ResourceTracker::default(),
            PrintWriter::Stdout,
        )
        .unwrap();

    let bytes = dump("test.py", None, &[], SessionRef::Running(&progress)).unwrap();
    let Session::Running(restored) = Dump::load(&bytes).unwrap().state else {
        panic!("expected running dump")
    };

    assert_eq!(complete_external_reduce(progress), MontyObject::int(6));
    assert_eq!(complete_external_reduce(*restored), MontyObject::int(6));
}

/// Resumes both external calls expected from the three-item reduce fixture.
fn complete_external_reduce(mut progress: RunProgress) -> MontyObject {
    for (expected_args, result) in [([1, 2], 3), ([3, 3], 6)] {
        let RunProgress::FunctionCall(call) = progress else {
            panic!("expected reduce callback, got {progress:?}")
        };
        assert_eq!(call.function_name, "ext_fn");
        assert_eq!(
            call.args.args().collect::<Vec<_>>(),
            expected_args.into_iter().map(MontyObject::int).collect::<Vec<_>>()
        );
        progress = call.resume(MontyObject::int(result), PrintWriter::Stdout).unwrap();
    }
    progress.into_complete().expect("expected Complete")
}

/// Nested caches around a host callable resume and store through ordinary frozen frames.
#[test]
fn external_function_in_cache_suspends() {
    let code = "import functools\ncached = functools.cache(functools.cache(ext_fn))\n[cached(1), cached(1), cached(2)]";
    let runner = MontyRun::new(
        code.to_owned(),
        "test.py",
        vec!["ext_fn".to_owned()],
        CompileOptions::default(),
    )
    .unwrap();
    let progress = runner
        .start(
            vec![MontyObject::function("ext_fn".to_owned(), None)],
            ResourceTracker::default(),
            PrintWriter::Disabled,
        )
        .unwrap();
    let bytes = dump("test.py", None, &[], SessionRef::Running(&progress)).unwrap();
    let Session::Running(restored) = Dump::load(&bytes).unwrap().state else {
        panic!("expected running dump")
    };
    for mut progress in [progress, *restored] {
        for arg in [1, 2] {
            let RunProgress::FunctionCall(call) = progress else {
                panic!("expected cache miss")
            };
            assert_eq!(call.function_name, "ext_fn");
            assert_eq!(call.args.args().collect::<Vec<_>>(), vec![MontyObject::int(arg)]);
            progress = call.resume(MontyObject::int(arg * 10), PrintWriter::Disabled).unwrap();
        }
        assert_eq!(
            progress.into_complete(),
            Some(MontyObject::list(vec![
                MontyObject::int(10),
                MontyObject::int(10),
                MontyObject::int(20)
            ]))
        );
    }
}

/// The frozen implementation is an interpreter detail and must not appear in
/// tracebacks when a suspended callback fails in the host.
#[test]
fn frozen_reduce_frame_is_hidden_from_traceback() {
    let code = "import functools\n\nfunctools.reduce(ext_fn, [1, 2])";
    let runner = MontyRun::new(
        code.to_owned(),
        "test.py",
        vec!["ext_fn".to_owned()],
        CompileOptions::default(),
    )
    .unwrap();
    let progress = runner
        .start(
            vec![MontyObject::function("ext_fn".to_owned(), None)],
            ResourceTracker::default(),
            PrintWriter::Stdout,
        )
        .unwrap();
    let RunProgress::FunctionCall(call) = progress else {
        panic!("expected reduce callback, got {progress:?}")
    };
    let error = MontyException::new(ExcType::ValueError, Some("callback failed".to_owned()));
    let error = call
        .resume(ExtFunctionResult::Error(error), PrintWriter::Stdout)
        .unwrap_err();

    insta::assert_snapshot!(error, @r#"
    Traceback (most recent call last):
      File "test.py", line 3, in <module>
        functools.reduce(ext_fn, [1, 2])
        ~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~
    ValueError: callback failed
    "#);
}

/// A `__deepcopy__` reaching an external function cannot suspend either: the
/// hook runs through `evaluate_function` like any other dunder, so the copy
/// raises `NotImplementedError` at the `ext_fn()` call site inside the hook
/// (documented in `limitations/copy.md`). Rust-side for the same reason as the
/// tests above: on CPython the external is an ordinary function and the copy
/// would succeed.
#[test]
fn external_function_in_deepcopy_raises_not_implemented() {
    let code = "import copy\n\n\nclass Foo:\n    def __deepcopy__(self, memo):\n        return ext_fn()\n\n\ncopy.deepcopy(Foo())";
    let mut ex = MontyRun::new(
        code.to_owned(),
        "test.py",
        vec!["ext_fn".to_owned()],
        CompileOptions::default(),
    )
    .unwrap();
    let err = ex
        .run_no_limits(vec![MontyObject::function("ext_fn", None)])
        .unwrap_err();
    assert_snapshot!(err.to_string(), @r#"
    Traceback (most recent call last):
      File "test.py", line 9, in <module>
        copy.deepcopy(Foo())
        ~~~~~~~~~~~~~~~~~~~~
      File "test.py", line 6, in __deepcopy__
        return ext_fn()
               ~~~~~~~~
    NotImplementedError: external function 'ext_fn' cannot suspend in this synchronous context
    "#);
}

/// A loop can suspend inside `__next__`; host errors retain both user traceback frames.
#[test]
fn external_function_in_next_suspends() {
    let code = "class Foo:\n    def __iter__(self):\n        return self\n\n    def __next__(self):\n        return ext_fn()\n\nfor _x in Foo():\n    pass";
    let runner = MontyRun::new(
        code.to_owned(),
        "test.py",
        vec!["ext_fn".to_owned()],
        CompileOptions::default(),
    )
    .unwrap();
    let progress = runner
        .start(
            vec![MontyObject::function("ext_fn", None)],
            ResourceTracker::default(),
            PrintWriter::Disabled,
        )
        .unwrap();
    let RunProgress::FunctionCall(call) = progress else {
        panic!("expected iterator callback")
    };
    let err = call
        .resume(
            ExtFunctionResult::Error(MontyException::new(ExcType::ValueError, Some("host failed".to_owned()))),
            PrintWriter::Disabled,
        )
        .unwrap_err();
    assert_snapshot!(err.to_string(), @r#"
    Traceback (most recent call last):
      File "test.py", line 8, in <module>
        for _x in Foo():
                  ~~~~~
      File "test.py", line 6, in __next__
        return ext_fn()
               ~~~~~~~~
    ValueError: host failed
    "#);
}

/// Native length and truthiness consumers impose a synchronous boundary;
/// handlers inside the hook and around its caller can both catch the error.
#[test]
fn native_truthiness_consumers_cannot_suspend() {
    for (slot, invocation, fallback) in [
        ("__len__", "random.Random(0).choices(obj, k=0)", "0"),
        ("__len__", "any([obj])", "0"),
        ("__bool__", "all([obj])", "False"),
    ] {
        let code = format!(
            "\
import random

class Subject:
    def {slot}(self):
        if self.catch_inside:
            try:
                ext_fn()
            except NotImplementedError as exc:
                messages.append(str(exc))
                return {fallback}
        return ext_fn()
messages = []
obj = Subject()
obj.catch_inside = True
{invocation}
obj.catch_inside = False
try:
    {invocation}
except NotImplementedError as exc:
    messages.append(str(exc))
messages"
        );
        let mut runner = MontyRun::new(code, "test.py", vec!["ext_fn".to_owned()], CompileOptions::default()).unwrap();
        let result = runner
            .run_no_limits(vec![MontyObject::function("ext_fn".to_owned(), None)])
            .unwrap();
        let message = "external function 'ext_fn' cannot suspend in this synchronous context".to_owned();
        assert_eq!(
            result,
            MontyObject::list([MontyObject::string(message.clone()), MontyObject::string(message)])
        );
    }
}

/// Iterator acquisition reports both the synchronous consumer and the suspended method in its traceback.
#[test]
fn synchronous_sum_acquisition_has_traceback() {
    let code = "class Iterable:\n    def __iter__(self):\n        return ext_fn()\n\nsum(Iterable())";
    let mut runner = MontyRun::new(
        code.to_owned(),
        "test.py",
        vec!["ext_fn".to_owned()],
        CompileOptions::default(),
    )
    .unwrap();
    let error = runner
        .run_no_limits(vec![MontyObject::function("ext_fn", None)])
        .unwrap_err();
    assert_snapshot!(error, @r#"
    Traceback (most recent call last):
      File "test.py", line 5, in <module>
        sum(Iterable())
        ~~~~~~~~~~~~~~~
      File "test.py", line 3, in __iter__
        return ext_fn()
               ~~~~~~~~
    NotImplementedError: external function 'ext_fn' cannot suspend in this synchronous context
    "#);
}

/// Synchronous consumers reject both direct host calls and calls inside Python frames, without
/// consuming an outer handler or retaining pending arguments after the rejection.
#[cfg(feature = "test-hooks")]
#[test]
fn synchronous_iteration_rejection_restores_state() {
    let code = r#"
import functools

class RecoverIter:
    def __iter__(self):
        items = [1, 2]
        try:
            ext_fn(items)
        except NotImplementedError:
            return iter(items)

class RecoverNext:
    def __iter__(self):
        return self
    def __next__(self):
        try:
            return ext_fn(['owned'])
        except NotImplementedError:
            raise StopIteration

class FailIter:
    def __iter__(self):
        return ext_fn(['owned'])

class DirectNext:
    def __iter__(self):
        return self
    __next__ = functools.partial(ext_fn, ['owned'])

for _ in range(3):
    assert list._sync(RecoverIter()) == [1, 2]
    assert list._sync(RecoverNext()) == []
    try:
        list._sync(FailIter())
        assert False, 'expected synchronous acquisition to fail'
    except NotImplementedError as exc:
        assert str(exc) == "external function 'ext_fn' cannot suspend in this synchronous context"
    try:
        list._sync(DirectNext())
        assert False, 'expected synchronous advancement to fail'
    except NotImplementedError as exc:
        assert str(exc) == "external function 'ext_fn' cannot suspend in this synchronous context"
    for constructor in (map, filter):
        for callback in (ext_fn, lambda item: ext_fn(item)):
            source = iter([['owned'], ['remaining']])
            adapted = constructor(callback, source)
            try:
                list._sync(adapted)
                assert False, 'expected synchronous callback to fail'
            except NotImplementedError as exc:
                assert str(exc) == "external function 'ext_fn' cannot suspend in this synchronous context"
            assert next(source) == ['remaining']
    assert list._sync(RecoverIter()) == [1, 2]
42
"#;
    let mut runner = MontyRun::new(
        code.to_owned(),
        "test.py",
        vec!["ext_fn".to_owned()],
        CompileOptions::default(),
    )
    .unwrap();
    assert_eq!(
        runner
            .run_no_limits(vec![MontyObject::function("ext_fn", None)])
            .unwrap(),
        MontyObject::int(42)
    );
}

/// Rejecting native re-entry after dispatch must pop the unexecuted frame and release its budget.
#[cfg(feature = "test-hooks")]
#[test]
fn synchronous_iteration_reentry_limit_restores_state() {
    let code = r"
class Recursive:
    def __iter__(self):
        list._sync(self)
        return iter([])

class Ordinary:
    def __iter__(self):
        return iter([1, 2])

for _ in range(3):
    try:
        list._sync(Recursive())
        assert False, 'expected the native re-entry limit'
    except RecursionError as exc:
        assert str(exc) == 'maximum recursion depth exceeded'
    assert list._sync(Ordinary()) == [1, 2]
42
";
    let mut runner = MontyRun::new(code.to_owned(), "test.py", vec![], CompileOptions::default()).unwrap();
    assert_eq!(runner.run_no_limits(vec![]).unwrap(), MontyObject::int(42));
}

/// Rejected suspensions are raised inside the key function's frame, where an
/// ordinary `try`/`except` can catch them and let the sort complete.
#[test]
fn not_implemented_in_sort_key_catchable_inside_key_fn() {
    let code = "
def key_fn(x):
    try:
        ext_fn()
    except NotImplementedError:
        return -x
    return 0

sorted([1, 2, 3], key=key_fn)
";
    let mut ex = MontyRun::new(
        code.to_owned(),
        "test.py",
        vec!["ext_fn".to_owned()],
        CompileOptions::default(),
    )
    .unwrap();
    let result = ex
        .run_no_limits(vec![MontyObject::function("ext_fn".to_owned(), None)])
        .unwrap();
    assert_eq!(
        result,
        MontyObject::list([MontyObject::int(3), MontyObject::int(2), MontyObject::int(1)])
    );
}

/// An uncaught key-function error returns to the sorting call before an outer
/// handler runs, preserving the synchronous evaluation boundary.
#[test]
fn not_implemented_in_sort_key_catchable_outside_key_fn() {
    let code = "
seen = []

def key_fn(x):
    seen.append(x)
    ext_fn()

try:
    sorted([1, 2], key=key_fn)
except NotImplementedError:
    seen.append('caught')
seen.append('after')
seen
";
    let mut ex = MontyRun::new(
        code.to_owned(),
        "test.py",
        vec!["ext_fn".to_owned()],
        CompileOptions::default(),
    )
    .unwrap();
    let result = ex
        .run_no_limits(vec![MontyObject::function("ext_fn".to_owned(), None)])
        .unwrap();
    assert_eq!(
        result,
        MontyObject::list([
            MontyObject::int(1),
            MontyObject::string("caught".to_owned()),
            MontyObject::string("after".to_owned()),
        ])
    );
}

/// The traceback identifies `list.sort()` and its key function without a context prefix.
#[test]
fn not_implemented_in_list_sort_key_has_traceback() {
    let code = "[1, 2].sort(key=lambda x: ext_fn())";
    let mut ex = MontyRun::new(
        code.to_owned(),
        "test.py",
        vec!["ext_fn".to_owned()],
        CompileOptions::default(),
    )
    .unwrap();
    let err = ex
        .run_no_limits(vec![MontyObject::function("ext_fn".to_owned(), None)])
        .unwrap_err();
    assert_snapshot!(err.to_string(), @r#"
    Traceback (most recent call last):
      File "test.py", line 1, in <module>
        [1, 2].sort(key=lambda x: ext_fn())
        ~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~
      File "test.py", line 1, in <lambda>
        [1, 2].sort(key=lambda x: ext_fn())
                                  ~~~~~~~~
    NotImplementedError: external function 'ext_fn' cannot suspend in this synchronous context
    "#);
}

/// Comparison dunders reject suspension synchronously and leave outer exception handlers usable.
#[test]
fn rich_comparison_external_calls_cannot_suspend() {
    let mut messages = Vec::new();
    for (method, op) in [
        ("__eq__", "=="),
        ("__ne__", "!="),
        ("__lt__", "<"),
        ("__le__", "<="),
        ("__gt__", ">"),
        ("__ge__", ">="),
    ] {
        let code = format!(
            "class Compare:\n    def {method}(self, other):\n        return ext_fn()\n\
             try:\n    Compare() {op} 0\nexcept NotImplementedError as exc:\n    message = str(exc)\nmessage"
        );
        let mut run = MontyRun::new(code, "test.py", vec!["ext_fn".to_owned()], CompileOptions::default()).unwrap();
        let result = run
            .run_no_limits(vec![MontyObject::function("ext_fn".to_owned(), None)])
            .unwrap();
        messages.push(result.as_ref().as_str().unwrap().to_owned());
    }
    assert_snapshot!(messages.join("\n"), @"
    external function 'ext_fn' cannot suspend in this synchronous context
    external function 'ext_fn' cannot suspend in this synchronous context
    external function 'ext_fn' cannot suspend in this synchronous context
    external function 'ext_fn' cannot suspend in this synchronous context
    external function 'ext_fn' cannot suspend in this synchronous context
    external function 'ext_fn' cannot suspend in this synchronous context
    ");
}

/// Synchronous adaptor callbacks report a generic error with the consuming expression in the traceback.
/// `accumulate` needs two items, since the first is yielded untouched.
#[test]
fn external_function_as_itertools_callable_raises_not_implemented() {
    let mut errors = Vec::new();
    for call in [
        "itertools.takewhile(ext_fn, [1])",
        "itertools.dropwhile(ext_fn, [1])",
        "itertools.filterfalse(ext_fn, [1])",
        "itertools.starmap(ext_fn, [(1,)])",
        "itertools.accumulate([1, 2], ext_fn)",
        "itertools.groupby([1], ext_fn)",
    ] {
        let expr = format!("list({call})");
        let code = format!("import itertools\n\n{expr}");
        let mut ex = MontyRun::new(code, "test.py", vec!["ext_fn".to_owned()], CompileOptions::default()).unwrap();
        let err = ex
            .run_no_limits(vec![MontyObject::function("ext_fn".to_owned(), None)])
            .unwrap_err();
        errors.push(err.to_string());
    }
    assert_snapshot!(errors.join("\n\n"), @r#"
    Traceback (most recent call last):
      File "test.py", line 3, in <module>
        list(itertools.takewhile(ext_fn, [1]))
        ~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~
    NotImplementedError: external function 'ext_fn' cannot suspend in this synchronous context

    Traceback (most recent call last):
      File "test.py", line 3, in <module>
        list(itertools.dropwhile(ext_fn, [1]))
        ~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~
    NotImplementedError: external function 'ext_fn' cannot suspend in this synchronous context

    Traceback (most recent call last):
      File "test.py", line 3, in <module>
        list(itertools.filterfalse(ext_fn, [1]))
        ~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~
    NotImplementedError: external function 'ext_fn' cannot suspend in this synchronous context

    Traceback (most recent call last):
      File "test.py", line 3, in <module>
        list(itertools.starmap(ext_fn, [(1,)]))
        ~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~
    NotImplementedError: external function 'ext_fn' cannot suspend in this synchronous context

    Traceback (most recent call last):
      File "test.py", line 3, in <module>
        list(itertools.accumulate([1, 2], ext_fn))
        ~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~
    NotImplementedError: external function 'ext_fn' cannot suspend in this synchronous context

    Traceback (most recent call last):
      File "test.py", line 3, in <module>
        list(itertools.groupby([1], ext_fn))
        ~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~~
    NotImplementedError: external function 'ext_fn' cannot suspend in this synchronous context
    "#);
}

/// Monty classes inherit only from classes and `object`, so a native base
/// CPython accepts is a `TypeError` (see `limitations/classes.md`). Kept as a
/// Rust-side test because the comparative test-case suite cannot cover it.
#[test]
fn class_with_native_base_raises_type_error() {
    for (code, base) in [
        ("type('A', (int,), {})", "int"),
        ("class B(bytearray):\n    pass", "bytearray"),
        ("class E(ValueError):\n    pass", "ValueError"),
    ] {
        let mut ex = MontyRun::new(code.to_owned(), "test.py", vec![], CompileOptions::default()).unwrap();
        let err = ex.run_no_limits(vec![]).unwrap_err();
        assert_eq!(
            err.message(),
            Some(
                format!(
                    "Monty does not support subclassing '{base}': classes can only inherit from classes defined in \
                     Python, object and type"
                )
                .as_str()
            )
        );
    }
}

/// A user class and `object` are valid bases for the 3-arg `type()` form.
#[test]
fn dynamic_type_with_user_class_base_succeeds() {
    let code =
        "A = type('A', (), {'x': 1})\nB = type('B', (A, object), {'y': 2})\nb = B()\nassert b.x == 1\nassert b.y == 2";
    let mut ex = MontyRun::new(code.to_owned(), "test.py", vec![], CompileOptions::default()).unwrap();
    ex.run_no_limits(vec![]).unwrap();
}

/// In module-slot frames `globals()` returns a fresh snapshot of the bound module
/// globals (matching module-scope `locals()`; see `limitations/eval_exec.md`),
/// so two calls return distinct dicts, writes do not mutate module globals,
/// module-level dunders are omitted, and keys follow compiler slot order rather
/// than runtime assignment order.
#[test]
fn module_slot_globals_returns_snapshot() {
    let code = "\
x = 10
g = globals()
assert g is not globals(), 'expected distinct snapshot dicts'
assert '__name__' not in g, 'expected module dunders to be omitted'
g['x'] = 99
g['added'] = 123
assert x == 10
assert 'added' not in globals(), 'expected write to snapshot not to bind a global'

def in_func():
    fg = globals()
    assert fg is not globals(), 'expected distinct snapshot dicts in function'
    fg['x'] = 77
    return x

assert in_func() == 10

def bind_first():
    global first
    first = 1

second = 2
bind_first()
assert [k for k in globals() if k in ('first', 'second')] == ['first', 'second']
";
    let mut ex = MontyRun::new(code.to_owned(), "test.py", vec![], CompileOptions::default()).unwrap();
    ex.run_no_limits(vec![]).unwrap();
}

/// The 3-arg `type()` form rejects non-string namespace keys with a
/// `TypeError` — CPython only emits a `RuntimeWarning`, and Monty has no
/// warnings machinery, so silently accepting them would hide the mistake
/// (documented in `limitations/classes.md`). Kept as a Rust-side test
/// because CPython succeeds here, so the comparative test-case suite
/// cannot cover the divergence.
#[test]
fn dynamic_type_with_non_string_key_raises_type_error() {
    let code = "type('A', (), {1: 'one'})";
    let mut ex = MontyRun::new(code.to_owned(), "test.py", vec![], CompileOptions::default()).unwrap();
    let err = ex.run_no_limits(vec![]).unwrap_err();
    assert_eq!(
        err.to_string(),
        "Traceback (most recent call last):\n  File \"test.py\", line 1, in <module>\n    type('A', (), {1: 'one'})\n    ~~~~~~~~~~~~~~~~~~~~~~~~~\nTypeError: non-string key (int) in the namespace of class 'A'"
    );
}

// === Instance output-conversion tests ===
// Sandbox-defined class instances convert structurally to `ClassInstance`
// values: a user `__repr__` never runs during conversion, so it cannot mutate
// the containing collection. These containers keep all elements, and
// `Evil.__repr__` never fires.

/// Structured `ClassInstance` a sandbox `Evil()` instance converts to.
fn evil_instance() -> MontyObject {
    MontyObject::class_instance(
        MontyObject::class_type("Evil".to_owned(), MontyUuid::from_u128(0xE0), false, false, []),
        MontyUuid::from_u128(0xE1),
        vec![],
    )
}

/// Replaces the worker-generated (random) class/instance uuids in `obj` with the
/// deterministic ids [`evil_instance`] uses, so structural comparison works.
fn normalize_instance_uuids(obj: &mut MontyObject) {
    let (mut graph, root) = unstable::into_graph_parts(mem::replace(obj, MontyObject::none()));
    for node in graph.nodes_mut() {
        match node {
            MontyNode::ClassType(class) => class.id = MontyUuid::from_u128(0xE0),
            MontyNode::ClassInstance { instance_id, .. } => *instance_id = MontyUuid::from_u128(0xE1),
            _ => {}
        }
    }
    *obj = unstable::object_from_graph(graph, root).unwrap();
}

#[test]
fn output_list_with_nested_instance() {
    let code = "\
class Evil:
    def __repr__(self):
        lst.clear()
        return 'evil'

lst = [Evil(), 1, 2]
lst";
    let mut ex = MontyRun::new(code.to_owned(), "test.py", vec![], CompileOptions::default()).unwrap();
    let mut result = ex.run_no_limits(vec![]).unwrap();
    normalize_instance_uuids(&mut result);
    assert_eq!(
        result,
        MontyObject::list([evil_instance(), MontyObject::int(1), MontyObject::int(2)])
    );
}

#[test]
fn output_dict_with_nested_instance() {
    let code = "\
class Evil:
    def __repr__(self):
        d.clear()
        return 'evil'

d = {'k': Evil(), 'a': 1}
d";
    let mut ex = MontyRun::new(code.to_owned(), "test.py", vec![], CompileOptions::default()).unwrap();
    let mut result = ex.run_no_limits(vec![]).unwrap();
    normalize_instance_uuids(&mut result);
    assert_eq!(
        result,
        MontyObject::dict(vec![
            (MontyObject::string("k".to_owned()), evil_instance()),
            (MontyObject::string("a".to_owned()), MontyObject::int(1)),
        ])
    );
}

#[test]
fn output_deque_with_nested_instance() {
    let code = "\
from collections import deque

class Evil:
    def __repr__(self):
        d.clear()
        return 'evil'

d = deque([Evil(), 1, 2])
d";
    let mut ex = MontyRun::new(code.to_owned(), "test.py", vec![], CompileOptions::default()).unwrap();
    let mut result = ex.run_no_limits(vec![]).unwrap();
    normalize_instance_uuids(&mut result);
    assert_eq!(
        result,
        MontyObject::list([evil_instance(), MontyObject::int(1), MontyObject::int(2)])
    );
}

/// A sandbox class exports as a `ClassType` node, never its repr, and shares
/// that node with its instances whichever of the two is reached first.
/// The class is named `Evil` only so [`evil_instance`] builds its instance.
#[test]
fn output_sandbox_class_shares_node_with_instances() {
    let class = || MontyObject::class_type("Evil", MontyUuid::from_u128(0xE0), false, false, []);
    for (code, expected) in [
        ("Evil", class()),
        ("(Evil, Evil())", MontyObject::tuple([class(), evil_instance()])),
        ("(Evil(), Evil)", MontyObject::tuple([evil_instance(), class()])),
    ] {
        let code = format!("class Evil:\n    pass\n\n{code}");
        let mut ex = MontyRun::new(code, "test.py", vec![], CompileOptions::default()).unwrap();
        let mut result = ex.run_no_limits(vec![]).unwrap();
        normalize_instance_uuids(&mut result);
        assert_eq!(result, expected);
        // Equality is structural, so only the node count shows the class node is shared.
        assert_eq!(class_rules(result).len(), 1);
    }
}

/// Each exported class carries the `==` / `hash` rule the sandbox applies to
/// its instances, so a host proxy can follow it.
#[test]
fn output_class_types_carry_eq_and_hash_rules() {
    let code = "\
from dataclasses import dataclass

class Plain:
    pass

class EqOnly:
    def __eq__(self, other):
        return True

class EqHash:
    def __eq__(self, other):
        return True
    def __hash__(self):
        return 1

class NoHash:
    __hash__ = None

@dataclass
class Data:
    a: int
    b: int

@dataclass(frozen=True)
class Frozen:
    a: int

@dataclass(eq=False)
class NoEq:
    a: int

@dataclass
class OwnHash:
    a: int
    def __hash__(self):
        return 1

@dataclass
class OwnEq:
    a: int
    def __eq__(self, other):
        return True

(Plain(), EqOnly(), EqHash(), NoHash(), Data(1, 2), Frozen(1), NoEq(1), OwnHash(1), OwnEq(1))";
    let mut ex = MontyRun::new(code.to_owned(), "test.py", vec![], CompileOptions::default()).unwrap();
    let result = ex.run_no_limits(vec![]).unwrap();
    let fields = |names: &[&str]| names.iter().map(|name| (*name).to_owned()).collect::<Vec<_>>();
    assert_eq!(
        class_rules(result),
        vec![
            ("Plain".to_owned(), ClassEq::Identity, ClassHash::Identity),
            ("EqOnly".to_owned(), ClassEq::Custom, ClassHash::Unhashable),
            ("EqHash".to_owned(), ClassEq::Custom, ClassHash::Custom),
            ("NoHash".to_owned(), ClassEq::Identity, ClassHash::Unhashable),
            (
                "Data".to_owned(),
                ClassEq::Fields(fields(&["a", "b"])),
                ClassHash::Unhashable
            ),
            (
                "Frozen".to_owned(),
                ClassEq::Fields(fields(&["a"])),
                ClassHash::Fields(fields(&["a"]))
            ),
            ("NoEq".to_owned(), ClassEq::Identity, ClassHash::Identity),
            ("OwnHash".to_owned(), ClassEq::Fields(fields(&["a"])), ClassHash::Custom),
            ("OwnEq".to_owned(), ClassEq::Custom, ClassHash::Unhashable),
        ]
    );
}

/// A host class sent in and returned compares by identity: the sandbox never
/// learns how the host's class compares.
#[test]
fn output_host_class_type_compares_by_identity() {
    let instance = MontyObject::class_instance(
        MontyObject::class_type("Point", MontyUuid::from_u128(1), true, true, []),
        MontyUuid::from_u128(2),
        [],
    );
    let mut ex = MontyRun::new(
        "p".to_owned(),
        "test.py",
        vec!["p".to_owned()],
        CompileOptions::default(),
    )
    .unwrap();
    let result = ex.run_no_limits(vec![instance]).unwrap();
    assert_eq!(
        class_rules(result),
        vec![("Point".to_owned(), ClassEq::Identity, ClassHash::Identity)]
    );
}

/// The name and `==` / `hash` rules of every class node in `obj`, in graph order.
fn class_rules(obj: MontyObject) -> Vec<(String, ClassEq, ClassHash)> {
    let (graph, _) = unstable::into_graph_parts(obj);
    (graph.nodes().iter())
        .filter_map(|node| match node {
            MontyNode::ClassType(class) => Some((class.name.clone(), class.eq.clone(), class.hash.clone())),
            _ => None,
        })
        .collect()
}

/// A `groupby` key comparison that steps the same `groupby` and consumes the
/// pair it was comparing must not leave the skip loop with nothing to open a
/// group from.
///
/// Rust-side because CPython segfaults on this program (its `_grouper` reaches
/// through a parent whose state the comparison invalidated), so there is no
/// shared behaviour for a `test_cases` fixture to assert. Monty reads the next
/// pair instead, as CPython's own loop condition intends, and the run finishes
/// with an ordinary `StopIteration` the program can catch.
#[test]
fn reentrant_groupby_key_comparison_does_not_panic() {
    let code = "import itertools

depth = [0]
holder = [None]

class Key:
    def __eq__(self, other):
        if depth[0] == 0 and holder[0] is not None:
            depth[0] += 1
            try:
                key, group = next(holder[0])
                next(group, None)
            except StopIteration:
                pass
            depth[0] -= 1
        return False

grouped = itertools.groupby([Key(), Key(), Key(), Key(), Key()])
holder[0] = grouped
seen = 0
try:
    while True:
        next(grouped)
        seen += 1
except StopIteration:
    pass
seen";
    let mut ex = MontyRun::new(code.to_owned(), "test.py", vec![], CompileOptions::default()).unwrap();
    assert_eq!(ex.run_no_limits(vec![]).unwrap(), MontyObject::int(1));
}

/// Exporting a `functools.partial` runs the `__repr__` of its bound instance,
/// which can free an already-exported object; a later allocation reusing its
/// heap slot must export as itself, not as the freed object's node.
#[test]
fn export_pins_memoized_objects_across_a_user_repr() {
    let code = "import functools

class Holder:
    pass

class Mutator:
    def __repr__(self):
        inner.clear()
        holder.x = [9]
        return 'm'

inner = [[1, 2, 3]]
holder = Holder()
p = functools.partial(len, Mutator())
[inner, p, holder]";
    let mut ex = MontyRun::new(code.to_owned(), "test.py", vec![], CompileOptions::default()).unwrap();
    assert_eq!(
        ex.run_no_limits(vec![]).unwrap().py_repr(),
        "[[[1, 2, 3]], Repr('functools.partial(<built-in function len>, m)'), Holder(x=[9])]"
    );
}

/// `SystemExit.code` attribute resolution when uninitialized or constructed via `__new__`
/// must preserve its value across reading `.args` (which mutates `ExceptionArgs` representation).
#[test]
fn system_exit_code_after_args_access() {
    let code = "
se_new_single = SystemExit.__new__(SystemExit, 5)
assert se_new_single.code is None
assert se_new_single.args == (5,)
assert se_new_single.code is None

se_new_empty = SystemExit.__new__(SystemExit)
assert se_new_empty.code is None
assert se_new_empty.args == ()
assert se_new_empty.code is None

se_new_multi = SystemExit.__new__(SystemExit, 1, 2)
assert se_new_multi.code is None
assert se_new_multi.args == (1, 2)
assert se_new_multi.code is None

se_init = SystemExit(5)
assert se_init.code == 5
assert se_init.args == (5,)
assert se_init.code == 5
";
    let mut ex = MontyRun::new(code.to_owned(), "test.py", vec![], CompileOptions::default()).unwrap();
    ex.run_no_limits(vec![]).unwrap();
}

#[test]
fn export_preserves_terminal_error_from_carried_exception_repr() {
    let code = "
import functools

class Arg:
    def __str__(self):
        return 'x' * 2_000_000

class Obj:
    def __repr__(self):
        raise ValueError(Arg())

functools.partial(len, Obj())
";
    let mut ex = MontyRun::new(code.to_owned(), "test.py", vec![], CompileOptions::default()).unwrap();
    let tracker = ResourceTracker::new(ResourceLimits::default().max_memory(100_000));
    let err = ex.run(vec![], tracker, PrintWriter::Disabled).unwrap_err();
    assert_eq!(err.exc_type(), ExcType::MemoryError);
}

#[test]
fn unhandled_exception_with_failing_str_uses_fallback_message() {
    let cases = [
        (
            "class Bad:\n    def __str__(self):\n        raise RuntimeError('nope')\nraise ValueError(Bad())",
            Some("<exception str() failed>"),
        ),
        (
            "class Bad:\n    def __str__(self):\n        raise RuntimeError('nope')\ne = ValueError(Bad())\n_ = e.args\nraise e",
            Some("<exception str() failed>"),
        ),
        (
            "class Bad:\n    def __repr__(self):\n        raise RuntimeError('nope')\nraise ValueError(Bad(), 2)",
            Some("<exception str() failed>"),
        ),
        (
            "class Bad:\n    def __repr__(self):\n        raise RuntimeError('nope')\nraise KeyError(Bad())",
            Some("<exception str() failed>"),
        ),
    ];
    for (code, expected_msg) in cases {
        let mut ex = MontyRun::new(code.to_owned(), "test.py", vec![], CompileOptions::default()).unwrap();
        let err = ex.run_no_limits(vec![]).unwrap_err();
        assert_eq!(err.message(), expected_msg);
    }
}

#[test]
fn self_referential_exception_repr_and_str_terminate() {
    let cycle_list_code = "
lst = []
lst.append(lst)
e = ValueError(lst)
assert '...' in repr(e)
assert '...' in str(e)
";
    let mut ex = MontyRun::new(cycle_list_code.to_owned(), "test.py", vec![], CompileOptions::default()).unwrap();
    ex.run_no_limits(vec![]).unwrap();

    let self_cycle_code = "
e = ValueError()
e.args = (e,)
try:
    repr(e)
    assert False
except RecursionError:
    pass
try:
    str(e)
    assert False
except RecursionError:
    pass
";
    let mut ex = MontyRun::new(self_cycle_code.to_owned(), "test.py", vec![], CompileOptions::default()).unwrap();
    let tracker = ResourceTracker::new(ResourceLimits::default().max_recursion_depth(50));
    ex.run(vec![], tracker, PrintWriter::Disabled).unwrap();
}

#[test]
fn export_formats_carried_exception_with_failing_arg_str() {
    let code = "
import functools

class Bad:
    def __str__(self):
        raise RuntimeError('str boom')

class Obj:
    def __repr__(self):
        raise ValueError(Bad())

functools.partial(len, Obj())
";
    let mut ex = MontyRun::new(code.to_owned(), "test.py", vec![], CompileOptions::default()).unwrap();
    let out = ex.run_no_limits(vec![]).unwrap();
    assert!(format!("{out:?}").contains("<exception str() failed>"));
}

#[test]
fn function_introspection_attributes() {
    let code = r"
def outer():
    x = 10
    def inner():
        return x
    return inner

fn = outer()
class C:
    def meth(self):
        pass
c = C()
(fn.__name__, fn.__qualname__, fn.__doc__, fn.__module__, c.meth.__name__, c.meth.__qualname__)
";
    let mut ex = MontyRun::new(code.to_owned(), "test.py", vec![], CompileOptions::default()).unwrap();
    let res = ex.run_no_limits(vec![]).unwrap();
    assert_eq!(
        res.py_repr(),
        "('inner', 'outer.<locals>.inner', None, '__main__', 'meth', 'C.meth')"
    );
}
