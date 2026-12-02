//! Argument binding for the lazy map iterator.

use std::{iter, mem};

use crate::{
    args::{ArgValues, FromArgs, KwargsValues},
    bytecode::{CallResult, VM},
    defer_drop, defer_drop_mut,
    exception_private::{ExcType, ExcTypeExt, RunResult},
    heap::{DropGuard, DropWithContext},
    types::{List, PyTrait, iter::checked_preallocation_hint, map_filter::MapFilter},
    value::Value,
};

/// Binds `map(function, iterable, *iterables, strict=False)` without consuming any source.
pub fn builtin_map(vm: &mut VM<'_>, args: ArgValues) -> RunResult<CallResult> {
    let keyword_count = args.keyword_count();
    if keyword_count > 1 {
        args.drop_with(vm);
        return Err(ExcType::type_error_method_at_most("map", 1, keyword_count, true));
    }
    let MapArgs { args, strict } = MapArgs::from_args(args, vm)?;
    let mut sources = DropGuard::new(args, vm);
    let strict = {
        let vm = sources.ctx();
        defer_drop!(strict, vm);
        strict.py_bool(vm)?
    };
    // CPython validates keywords and truth-tests strict before its bespoke positional arity check.
    if sources.as_parts().0.len() < 2 {
        return Err(ExcType::type_error_map_arity());
    }
    let (mut iterables, vm) = sources.into_parts();
    let function = iterables.remove(0);
    MapFilter::new_map(function, iterables, strict, vm)
}

/// Binds keywords before the custom positional-arity check and source acquisition.
#[derive(FromArgs)]
#[from_args(name = "map")]
struct MapArgs {
    #[from_args(varargs)]
    args: Vec<Value>,
    #[from_args(kw_only, default = Value::Bool(false))]
    strict: Value,
}

/// Materializes map results for sessions from before dump version 17.
pub(crate) fn legacy_map(vm: &mut VM<'_>, args: ArgValues) -> RunResult<Value> {
    if args.count() < 2 && !args.has_kwargs() {
        args.drop_with(vm.heap);
        return Err(ExcType::type_error_map_arity());
    }
    let LegacyMapArgs {
        function,
        first_iterable,
        extra_iterables,
    } = LegacyMapArgs::from_args(args, vm)?;
    defer_drop!(function, vm);
    defer_drop_mut!(extra_iterables, vm);

    let first_iter = first_iterable.into_py_iter(vm)?.require_synchronous(vm)?;
    defer_drop!(first_iter, vm);
    let mut first_iter = first_iter.read(vm);

    let extra_iterators: Vec<Value> = Vec::with_capacity(extra_iterables.len());
    defer_drop_mut!(extra_iterators, vm);

    for iterable in extra_iterables.drain(..) {
        extra_iterators.push(iterable.into_py_iter(vm)?.require_synchronous(vm)?);
    }

    // Validate and clamp the iterator's hint before reserving native memory.
    let hint = first_iter.iter_size_hint(vm);
    let capacity = checked_preallocation_hint(hint, mem::size_of::<Value>(), vm.heap.tracker())?;
    let out = Vec::with_capacity(capacity);
    defer_drop_mut!(out, vm);

    let mut extra_iterators = extra_iterators.iter().map(|value| value.read(vm)).collect::<Vec<_>>();
    match extra_iterators.as_mut_slice() {
        [] => {
            while let Some(item) = first_iter.py_next(vm)? {
                let args = ArgValues::One(item);
                out.push(vm.evaluate_function(function, args)?);
            }
        }
        [single] => {
            while let Some(arg1) = first_iter.py_next(vm)? {
                let mut arg1_guard = DropGuard::new(arg1, vm);
                let Some(arg2) = single.py_next(arg1_guard.ctx())? else {
                    break;
                };
                let (arg1, vm) = arg1_guard.into_parts();
                let args = ArgValues::Two(arg1, arg2);
                out.push(vm.evaluate_function(function, args)?);
            }
        }
        multiple => 'outer: loop {
            let items = Vec::with_capacity(1 + multiple.len());
            defer_drop_mut!(items, vm);

            for result in iter::once(first_iter.py_next(vm)).chain(multiple.iter_mut().map(|iter| iter.py_next(vm))) {
                if let Some(item) = result? {
                    items.push(item);
                } else {
                    break 'outer;
                }
            }

            let args = ArgValues::ArgsKargs {
                args: mem::take(items),
                kwargs: KwargsValues::Empty,
            };

            out.push(vm.evaluate_function(function, args)?);
        },
    }

    Ok(Value::allocate(List::new(mem::take(out)), vm.heap))
}

#[derive(FromArgs)]
#[from_args(name = "map")]
struct LegacyMapArgs {
    #[from_args(pos_only)]
    function: Value,
    #[from_args(pos_only)]
    first_iterable: Value,
    #[from_args(varargs)]
    extra_iterables: Vec<Value>,
}
