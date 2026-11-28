//! Implementation of the enumerate() builtin function.

use num_bigint::BigInt;
use smallvec::smallvec;

use crate::{
    args::ArgValues,
    builtins::{Builtins, BuiltinsFunctions},
    bytecode::{CallResult, VM},
    defer_drop,
    exception_private::{ExcType, ExcTypeExt, RunResult},
    heap::{DropGuard, DropWithContext, Heap},
    os_dispatch::PostConversionEffect,
    types::{List, LongInt, OpenFile, allocate_tuple},
    value::Value,
};

/// Implementation of the `enumerate()` builtin function.
///
/// Returns a list of `(index, value)` tuples; on an unread file, yields the
/// host read that loads its buffer and replays the call.
pub fn builtin_enumerate(vm: &mut VM<'_>, args: ArgValues) -> RunResult<CallResult> {
    let (iterable, start) = extract_enumerate_args(args, vm)?;
    // CPython validates `start` before acquiring the iterator.
    let mut iterable_guard = DropGuard::new(iterable, vm);
    let (_, vm) = iterable_guard.as_parts_mut();
    let mut index = {
        defer_drop!(start, vm);
        EnumIndex::from_start(start.as_ref(), vm)?
    };
    let (iterable, vm) = iterable_guard.into_parts();
    let iter = iterable.into_py_iter(vm)?.require_synchronous(vm)?;
    defer_drop!(iter, vm);

    if let Some(file) = iter.read_as::<OpenFile>(vm.heap)
        && file.needs_buffer_load(vm)
    {
        let effect = PostConversionEffect::LoadThenCall {
            file_id: file.id(),
            callable: Value::Builtin(Builtins::Function(BuiltinsFunctions::Enumerate)),
            args: ArgValues::Two(iter.clone_with_heap(vm.heap), index.into_value(vm.heap)),
        };
        return Ok(file.buffer_load_call(vm, effect));
    }

    let mut iter = iter.read(vm);
    let result: Vec<Value> = Vec::new();
    let mut result_guard = DropGuard::new(result, vm);
    let (result, vm) = result_guard.as_parts_mut();

    while let Some(item) = iter.py_next(vm)? {
        let idx = index.next_value(vm.heap);
        let tuple_val = allocate_tuple(smallvec![idx, item], vm.heap);
        result.push(tuple_val);
    }

    let (result, vm) = result_guard.into_parts();
    Ok(CallResult::Value(Value::allocate(List::new(result), vm.heap)))
}

/// Counter for `enumerate()`, staying in `i64` until it crosses `i64::MAX`.
enum EnumIndex {
    Small(i64),
    Big(BigInt),
}

impl EnumIndex {
    fn from_start(start: Option<&Value>, vm: &mut VM<'_>) -> RunResult<Self> {
        match start {
            None => Ok(Self::Small(0)),
            Some(Value::Int(n)) => Ok(Self::Small(*n)),
            Some(Value::Bool(b)) => Ok(Self::Small(i64::from(*b))),
            Some(v) => {
                let indexed = v.py_index(vm)?;
                defer_drop!(indexed, vm);
                Ok(match indexed {
                    Value::Int(n) => Self::Small(*n),
                    Value::Bool(b) => Self::Small(i64::from(*b)),
                    other => {
                        let big = other.as_long_int(vm).expect("py_index returned an integer");
                        Self::Big(big.clone())
                    }
                })
            }
        }
    }

    fn into_value(self, heap: &Heap) -> Value {
        match self {
            Self::Small(n) => Value::Int(n),
            Self::Big(n) => LongInt::new(n).into_value(heap),
        }
    }

    fn next_value(&mut self, heap: &Heap) -> Value {
        match self {
            Self::Small(n) => {
                let current = Value::Int(*n);
                if let Some(next) = n.checked_add(1) {
                    *n = next;
                } else {
                    *self = Self::Big(BigInt::from(*n) + 1);
                }
                current
            }
            Self::Big(n) => {
                let current = LongInt::new(n.clone()).into_value(heap);
                *n += 1;
                current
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
}

/// The `enumerate(iterable=..., start=...)` form: CPython accepts both
/// keyword orders, checking `start` first and reporting the first
/// out-of-place name.
fn two_kwarg_form(kv0: (Value, Value), kv1: (Value, Value), vm: &mut VM<'_>) -> RunResult<(Value, Option<Value>)> {
    // Decide the shape by reference before any ownership moves.
    let swapped = key_check(&kv0.0, "start", vm).is_ok();
    let checked = if swapped {
        key_check(&kv1.0, "iterable", vm)
    } else {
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
    let Some(key) = key.as_either_str(vm.heap) else {
        return Err(ExcType::type_error_kwargs_nonstring_key());
    };
    let key = key.as_str(vm.interns);
    if key == expected {
        Ok(())
    } else {
        Err(ExcType::type_error_invalid_keyword_argument("enumerate", key))
    }
}
