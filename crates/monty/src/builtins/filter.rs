//! Argument binding for the lazy filter iterator.

use crate::{
    args::ArgValues,
    bytecode::{CallResult, VM},
    defer_drop,
    exception_private::RunResult,
    heap::DropGuard,
    predicate::call_predicate,
    types::{List, PyTrait, map_filter::MapFilter},
    value::Value,
};

/// Acquires the source iterator at construction, leaving predicate calls until advancement.
pub fn builtin_filter(vm: &mut VM<'_>, args: ArgValues) -> RunResult<CallResult> {
    let args = args.reject_kwargs("filter", vm.heap)?;
    let (function, iterable) = args.get_two_args("filter", vm.heap)?;
    MapFilter::new_filter(function, iterable, vm)
}

/// Materializes filter results for sessions from before dump version 17.
pub(crate) fn legacy_filter(vm: &mut VM<'_>, args: ArgValues) -> RunResult<Value> {
    let (function, iterable) = args.get_two_args("filter", vm.heap)?;
    defer_drop!(function, vm);

    let iter = iterable.into_py_iter(vm)?.require_synchronous(vm)?;
    defer_drop!(iter, vm);
    let mut iter = iter.read(vm);

    let mut out_guard = DropGuard::new(Vec::new(), vm);
    let (out, vm) = out_guard.as_parts_mut();

    while let Some(item) = iter.py_next(vm)? {
        let mut item_guard = DropGuard::new(item, vm);
        let (item, vm) = item_guard.as_parts_mut();
        let should_include = if let Value::None = function {
            item.py_bool(vm)?
        } else {
            call_predicate(function, item, vm)?
        };

        if should_include {
            out.push(item_guard.into_inner());
        }
    }

    let (out, vm) = out_guard.into_parts();
    Ok(Value::allocate(List::new(out), vm.heap))
}
