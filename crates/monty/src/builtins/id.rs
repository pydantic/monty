//! Implementation of the id() builtin function.

use crate::{args::ArgValues, bytecode::VM, exception_private::RunResult, guard, value::Value};

/// Implementation of the id() builtin function.
///
/// Returns the identity of an object (unique integer for the object's lifetime).
pub fn builtin_id(vm: &mut VM<'_>, args: ArgValues) -> RunResult<Value> {
    let value = args.get_one_arg("id", vm.heap)?;
    guard!(value, vm);

    Ok(value.id().into_value(vm.heap))
}
