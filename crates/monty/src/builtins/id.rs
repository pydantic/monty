//! Implementation of the id() builtin function.

use crate::{
    args::{ArgValues, One},
    bytecode::VM,
    exception_private::RunResult,
    value::Value,
};

/// Implementation of the id() builtin function.
///
/// Returns the identity of an object (unique integer for the object's lifetime).
pub fn builtin_id(vm: &mut VM<'_>, args: ArgValues) -> RunResult<Value> {
    args.bind_pos("id", vm, |One(value), vm| Ok(value.id().into_value(vm.heap)))
}
