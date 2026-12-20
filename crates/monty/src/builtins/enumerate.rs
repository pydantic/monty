//! Argument binding for the lazy `enumerate` iterator.

use crate::{
    args::ArgValues,
    bytecode::VM,
    exception_private::{ExcType, ExcTypeExt, RunResult},
    heap::{DropGuard, DropWithContext, HeapReadOutput},
    types::itertools::{Enumerate, ItertoolsIter},
    value::Value,
};

/// `enumerate(iterable, start=0)`: checks `start` and resolves the iterator
/// without drawing an item.
pub fn builtin_enumerate(vm: &mut VM<'_>, args: ArgValues) -> RunResult<Value> {
    let (iterable, start) = extract_enumerate_args(args, vm)?;
    // CPython converts `start` before it asks for the iterator.
    let mut iterable_guard = DropGuard::new(iterable, vm);
    let index = start_index(start, iterable_guard.ctx())?;
    let (iterable, vm) = iterable_guard.into_parts();
    let mut index_guard = DropGuard::new(index, vm);
    let vm = index_guard.ctx();
    let source = iterable.into_py_iter(vm)?.require_synchronous(vm)?;
    let (index, vm) = index_guard.into_parts();
    Ok(Value::allocate(
        ItertoolsIter::Enumerate(Enumerate::new(source, index)),
        vm.heap,
    ))
}

/// The first index: `0` by default, else `start`, which must be an `int`.
fn start_index(start: Option<Value>, vm: &mut VM<'_>) -> RunResult<Value> {
    match start {
        None => Ok(Value::Int(0)),
        Some(Value::Bool(start)) => Ok(Value::Int(i64::from(start))),
        Some(start @ Value::Int(_)) => Ok(start),
        Some(start) => {
            if let Value::Ref(id) = &start
                && matches!(vm.heap.read(*id), HeapReadOutput::LongInt(_))
            {
                Ok(start)
            } else {
                let error = ExcType::type_error_not_integer(&start.py_type_name(vm));
                start.drop_with(vm);
                Err(error)
            }
        }
    }
}

/// Extracts `enumerate(iterable, start=0)` arguments, faithfully mirroring
/// CPython's hand-written `enumerate_vectorcall` (Objects/enumobject.c) —
/// which `#[derive(FromArgs)]` cannot express. Its quirks are deliberate:
/// keyword names are validated by *position* against the accepted shapes, and
/// zero positionals with an unrecognised keyword shape reports the missing
/// `iterable` even when `iterable=` was actually passed.
fn extract_enumerate_args(args: ArgValues, vm: &mut VM<'_>) -> RunResult<(Value, Option<Value>)> {
    let (mut pos, kwargs) = args.into_parts();
    let n_pos = pos.len();
    let total = n_pos + kwargs.len();
    let mut kw = kwargs.into_iter();
    // Pull up to two of each stream; each accepted call shape is one pattern
    // arm, and the catch-all owns the leftovers on the arity-error path.
    match (pos.next(), pos.next(), kw.next(), kw.next()) {
        // enumerate(x) / enumerate(x, s)
        (Some(iterable), start, None, None) if total <= 2 => Ok((iterable, start)),
        // enumerate(x, start=s)
        (Some(iterable), None, Some(kv), None) => match take_kwarg(kv, "start", vm) {
            Ok(start) => Ok((iterable, Some(start))),
            Err(err) => {
                iterable.drop_with(vm);
                Err(err)
            }
        },
        // enumerate(iterable=x)
        (None, None, Some(kv), None) => Ok((take_kwarg(kv, "iterable", vm)?, None)),
        // enumerate(iterable=x, start=s) — either keyword order
        (None, None, Some(kv0), Some(kv1)) if total == 2 => two_kwarg_form(kv0, kv1, vm),
        // Anything else is an arity error.
        (p0, p1, k0, k1) => {
            ((p0, p1), (k0, k1)).drop_with(vm);
            pos.drop_with(vm);
            kw.drop_with(vm);
            if n_pos == 0 {
                // CPython reports the missing `iterable` for every
                // zero-positional shape it doesn't recognise — even
                // `enumerate(start=1, x=1, iterable=[1])`.
                Err(ExcType::type_error_missing_required_no_pos("enumerate", "iterable"))
            } else {
                // `n_pos > 0` in this arm, so never the all-keyword wording.
                Err(ExcType::type_error_method_at_most("enumerate", 2, total, false))
            }
        }
    }
    // drop-lint: ignore drop args::ArgPosIter — TODO: triage refcount finding.
    // drop-lint: ignore drop args::KwargsValuesIter — TODO: triage refcount finding.
}

/// The `enumerate(iterable=..., start=...)` form: CPython accepts both
/// keyword orders, checking `start` first and reporting the first
/// out-of-place name.
fn two_kwarg_form(kv0: (Value, Value), kv1: (Value, Value), vm: &mut VM<'_>) -> RunResult<(Value, Option<Value>)> {
    // Decide the shape by reference before any ownership moves.
    // drop-lint: ignore drop std::result::Result<(), exception_private::RunError> -- TODO: triage
    let swapped = key_check(&kv0.0, "start", vm).is_ok();
    let checked = if swapped {
        key_check(&kv1.0, "iterable", vm)
    } else {
        // drop-lint: ignore 2 call std::result::Result<(), exception_private::RunError> -- TODO: triage
        key_check(&kv0.0, "iterable", vm).and(key_check(&kv1.0, "start", vm))
    };
    match checked {
        Ok(()) => {
            let ((key0, val0), (key1, val1)) = (kv0, kv1);
            (key0, key1).drop_with(vm);
            Ok(if swapped {
                (val1, Some(val0))
            } else {
                (val0, Some(val1))
            })
        }
        Err(err) => {
            (kv0, kv1).drop_with(vm);
            Err(err)
        }
    }
}

/// Consumes a kwarg pair, returning its value if the key is `expected`.
fn take_kwarg(kv: (Value, Value), expected: &str, vm: &mut VM<'_>) -> RunResult<Value> {
    match key_check(&kv.0, expected, vm) {
        Ok(()) => {
            let (key, value) = kv;
            key.drop_with(vm);
            Ok(value)
        }
        Err(err) => {
            kv.drop_with(vm);
            Err(err)
        }
    }
}

/// Errors unless `key` is the string `expected`, mirroring CPython's
/// `check_keyword`: a non-string key raises `keywords must be strings`, any
/// other name the `invalid keyword argument` wording.
fn key_check(key: &Value, expected: &str, vm: &VM<'_>) -> RunResult<()> {
    let Some(key) = key.as_str(vm) else {
        return Err(ExcType::type_error_kwargs_nonstring_key());
    };
    if key == expected {
        Ok(())
    } else {
        Err(ExcType::type_error_invalid_keyword_argument("enumerate", key))
    }
}
