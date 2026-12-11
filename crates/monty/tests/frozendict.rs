//! `frozendict` behaviour that diverges from CPython, so cannot be a dual-run
//! datatest case; each divergence is recorded in `limitations/`.

use monty::MontyRun;
use monty_types::{CompileOptions, ExcType, MontyException, MontyObject};

/// `eval()` / `exec()` reject a frozendict namespace (`limitations/eval_exec.md`).
#[test]
fn eval_and_exec_reject_frozendict_namespaces() {
    for (code, message) in [
        (
            "eval('x', frozendict(x=1, __builtins__={}))",
            "eval() does not support frozendict globals",
        ),
        (
            "exec('y = 1', frozendict())",
            "exec() does not support frozendict globals",
        ),
        (
            "eval('a', {}, frozendict(a=1))",
            "eval() does not support frozendict locals",
        ),
        (
            "exec('q = 1', {}, frozendict())",
            "exec() does not support frozendict locals",
        ),
    ] {
        let err = run(code).expect_err(code);
        assert_eq!(err.exc_type(), ExcType::TypeError, "{code}");
        assert_eq!(err.message(), Some(message), "{code}");
    }
}

/// A frozendict memo is refused up front (`limitations/copy.md`).
#[test]
fn deepcopy_rejects_a_frozendict_memo() {
    let err = run("import copy\ncopy.deepcopy([1], frozendict())").expect_err("expected TypeError");
    assert_eq!(err.exc_type(), ExcType::TypeError);
    assert_eq!(
        err.message(),
        Some("deepcopy() memo must be a dict or None, not frozendict")
    );
}

/// A frozendict leaves the sandbox as a plain dict (`limitations/host-values.md`).
#[test]
fn frozendict_exports_as_dict() {
    let value = run("frozendict(a=1)").expect("expected a value");
    assert_eq!(
        value,
        MontyObject::dict([(MontyObject::string("a"), MontyObject::int(1))])
    );
}

/// Compiles and runs `code` with no resource limits.
fn run(code: &str) -> Result<MontyObject, MontyException> {
    let mut run = MontyRun::new(code.to_owned(), "test.py", vec![], CompileOptions::default()).expect("should parse");
    run.run_no_limits(vec![])
}
