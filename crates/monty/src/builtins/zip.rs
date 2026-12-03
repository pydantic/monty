//! Argument binding for `zip()`.

use crate::{
    args::{ArgValues, FromArgs},
    bytecode::{CallResult, VM},
    defer_drop, defer_drop_mut,
    exception_private::{ExcType, ExcTypeExt, RunResult},
    heap::{DropGuard, DropWithContext},
    types::{
        List, PyTrait, TupleVec, allocate_tuple,
        map_filter::{MapFilter, length_error},
    },
    value::Value,
};

pub(crate) fn builtin_zip(vm: &mut VM<'_>, args: ArgValues) -> RunResult<CallResult> {
    let keyword_count = args.keyword_count();
    if keyword_count > 1 {
        args.drop_with(vm);
        return Err(ExcType::type_error_method_at_most("zip", 1, keyword_count, true));
    }
    let ZipArgs { iterables, strict } = ZipArgs::from_args(args, vm)?;
    let mut iterables = DropGuard::new(iterables, vm);
    let strict = {
        let vm = iterables.ctx();
        defer_drop!(strict, vm);
        strict.py_bool(vm)?
    };
    let (iterables, vm) = iterables.into_parts();
    MapFilter::new_zip(iterables, strict, vm)
}

/// Materializes rows for sessions restored from version 17 or earlier.
pub(crate) fn legacy_zip(vm: &mut VM<'_>, args: ArgValues) -> RunResult<Value> {
    let ZipArgs { iterables, strict } = ZipArgs::from_args(args, vm)?;
    defer_drop_mut!(iterables, vm);
    // CPython's `strict` is truthy-checked (not strict typed), so test the raw
    // value rather than asking the macro to coerce to a strict `bool`.
    defer_drop!(strict, vm);
    let strict = strict.py_bool(vm)?;

    if iterables.is_empty() {
        return Ok(Value::allocate(List::new(Vec::new()), vm.heap));
    }

    let iterators: Vec<Value> = Vec::with_capacity(iterables.len());
    defer_drop_mut!(iterators, vm);
    for iterable in iterables.drain(..) {
        iterators.push(iterable.into_py_iter(vm)?.require_synchronous(vm)?);
    }
    let mut iterators = iterators.iter().map(|iter| iter.read(vm)).collect::<Vec<_>>();

    let mut result_guard = DropGuard::new(Vec::new(), vm);
    let (result, vm) = result_guard.as_parts_mut();

    'outer: loop {
        let mut items_guard = DropGuard::new(TupleVec::with_capacity(iterators.len()), vm);
        let (tuple_items, vm) = items_guard.as_parts_mut();

        for (i, iter) in iterators.iter_mut().enumerate() {
            if let Some(item) = iter.py_next(vm)? {
                tuple_items.push(item);
            } else {
                if strict {
                    if i > 0 {
                        return Err(length_error("zip", i, false));
                    }
                    for (j, remaining) in iterators.iter_mut().enumerate().skip(1) {
                        if let Some(extra) = remaining.py_next(vm)? {
                            extra.drop_with(vm);
                            return Err(length_error("zip", j, true));
                        }
                    }
                }

                break 'outer;
            }
        }

        let (tuple_items, vm) = items_guard.into_parts();
        let tuple_val = allocate_tuple(tuple_items, vm.heap);
        result.push(tuple_val);
    }

    let (result, vm) = result_guard.into_parts();
    Ok(Value::allocate(List::new(result), vm.heap))
}

#[derive(FromArgs)]
#[from_args(name = "zip")]
struct ZipArgs {
    #[from_args(varargs)]
    iterables: Vec<Value>,
    #[from_args(default = Value::Bool(false))]
    strict: Value,
}
