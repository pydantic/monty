//! Implementation of the all() builtin function.

use crate::{
    args::ArgValues,
    bytecode::{CallResult, VM},
    defer_drop,
    exception_private::RunResult,
    frozen::{FrozenFunction, FrozenFunctions},
    heap::DropGuard,
    modules::ModuleFunctions,
    types::{Instance, PyTrait},
    value::Value,
};

pub(crate) const SOURCE: &str = r"
def __monty_quantify(iterable, first, any_, truth):
    if first is not None and truth(first) == any_:
        return any_
    for item in iterable:
        if truth(item) == any_:
            return any_
    return not any_
";

/// Implementation of the all() builtin function.
///
/// Returns True if all elements of the iterable are true (or if the iterable is empty).
/// Short-circuits on the first falsy value.
pub fn builtin_all(vm: &mut VM<'_>, args: ArgValues) -> RunResult<CallResult> {
    let iterable = args.get_one_arg("all", vm.heap)?;
    quantify(vm, iterable, false)
}

pub(crate) fn quantify(vm: &mut VM<'_>, iterable: Value, any: bool) -> RunResult<CallResult> {
    let legacy = vm.interns.legacy_iterator_mode.is_some();
    if legacy || iterable.py_type(vm).is_sync_iterable() {
        quantify_inline(iterable, any, legacy, vm)
    } else {
        quantify_with_truth(iterable, Value::None, any, vm)
    }
}

fn quantify_with_truth(iterable: Value, first: Value, any: bool, vm: &mut VM<'_>) -> RunResult<CallResult> {
    vm.call_frozen_exact(
        FrozenFunction::Quantify,
        [
            iterable,
            first,
            Value::Bool(any),
            Value::ModuleFunction(ModuleFunctions::Frozen(FrozenFunctions::TruthTest)),
        ],
    )
}

fn quantify_inline(iterable: Value, any: bool, legacy: bool, vm: &mut VM<'_>) -> RunResult<CallResult> {
    defer_drop!(iterable, vm);
    let iter = iterable.py_iter(vm)?.require_synchronous(vm)?;
    defer_drop!(iter, vm);
    let mut source = iter.read(vm);
    let mut count = 0;
    while let Some(item) = source.py_next(vm)? {
        let mut item = DropGuard::new(item, vm);
        let (value, vm) = item.as_parts_mut();
        if !legacy {
            count += 1;
            vm.heap.tracker().check_time_every(count)?;
            if value.get_as::<Instance>(vm.heap).is_some() {
                let (value, vm) = item.into_parts();
                return quantify_with_truth(iter.clone_with_heap(vm.heap), value, any, vm);
            }
        }
        if value.py_bool(vm)? == any {
            return Ok(CallResult::Value(Value::Bool(any)));
        }
    }

    Ok(CallResult::Value(Value::Bool(!any)))
}
