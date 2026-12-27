//! Makes a program show its work, so that two interpreters can be compared line by line.

use ruff_python_ast::{Expr, Stmt, Suite};

use crate::syntax::{for_each_body, parse, write, write_expr};

/// What both interpreters run first. `_fz_obs` prints a value with its type; a set is printed
/// in sorted order since the two interpreters iterate one differently.
const PRELUDE: &str = "
def _fz_obs(value):
    if isinstance(value, (set, frozenset)):
        value = sorted(value, key=repr)
    print(type(value).__name__, repr(value)[:300])
class _fz_cm:
    def __enter__(self):
        return self
    def __exit__(self, *exc):
        return False
";

/// Replaces `_fz_obs` on CPython, which returns NumPy scalars where Monty returns Python ones
/// (see `docs/limitations/numpy.md`).
const CPYTHON_PRELUDE: &str = "
def _fz_obs(value):
    kind = type(value)
    if kind.__module__ == 'numpy' and kind.__name__ != 'ndarray' and hasattr(value, 'item'):
        value = value.item()
    if isinstance(value, (set, frozenset)):
        value = sorted(value, key=repr)
    print(type(value).__name__, repr(value)[:300])
";

/// Reports the exception a top-level statement raises, and lets the program go on.
const GUARD: &str = "
try:
    pass
except Exception as _fz_exc:
    print('EXC', type(_fz_exc).__name__, _fz_exc)
";

/// A program ready to run on Monty and on CPython.
pub struct Instrumented {
    pub monty: String,
    pub cpython: String,
}

/// Instruments a program: an `assert` and a bare expression print the value they compute, and
/// every top-level statement reports the exception it raises instead of ending the program.
pub fn instrument(body: &[Stmt]) -> Instrumented {
    let mut body: Suite = body.iter().cloned().collect();
    for_each_body(&mut body, &mut |block| {
        for stmt in block {
            let observed = match stmt {
                Stmt::Assert(assert) => Some(&*assert.test),
                Stmt::Expr(expr) if !matches!(*expr.value, Expr::StringLiteral(_)) => Some(&*expr.value),
                _ => None,
            };
            let call = observed.and_then(|value| parse(&format!("_fz_obs(({}))", write_expr(value))));
            if let Some(call) = call.and_then(|mut call| call.pop()) {
                *stmt = call;
            }
        }
    });
    let guard = parse(GUARD).and_then(|mut guard| guard.pop());
    let (future, rest): (Suite, Suite) = body.into_iter().partition(is_future_import);
    let guarded = rest.into_iter().map(|stmt| match guard.clone() {
        Some(Stmt::Try(mut guard)) => {
            guard.body[0] = stmt;
            Stmt::Try(guard)
        }
        _ => stmt,
    });
    let (future, guarded) = (write(&future), write(&guarded.collect::<Suite>()));
    Instrumented {
        monty: format!("{future}\n{PRELUDE}{guarded}\n"),
        cpython: format!("{future}\n{PRELUDE}{CPYTHON_PRELUDE}{guarded}\n"),
    }
}

fn is_future_import(stmt: &Stmt) -> bool {
    matches!(stmt, Stmt::ImportFrom(import) if import.module.as_ref().is_some_and(|module| module.as_str() == "__future__"))
}
