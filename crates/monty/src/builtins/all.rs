//! Implementation of the all() builtin function.

use crate::{args::ArgValues, bytecode::VM, exception_private::RunResult, guard, types::PyTrait, value::Value};

/// Implementation of the all() builtin function.
///
/// Returns True if all elements of the iterable are true (or if the iterable is empty).
/// Short-circuits on the first falsy value.
pub fn builtin_all(vm: &mut VM<'_>, args: ArgValues) -> RunResult<Value> {
    let iterable = args.get_one_arg("all", vm.heap)?;
    guard!(iterable, vm);
    let iter = iterable.py_iter(vm)?.require_synchronous(vm)?;
    guard!(iter, vm);
    let mut iter = iter.read(vm);

    while let Some(item) = iter.py_next(vm)? {
        guard!(item, vm);
        if !item.py_bool_sync(vm)? {
            return Ok(Value::Bool(false));
        }
    }

    Ok(Value::Bool(true))
}
