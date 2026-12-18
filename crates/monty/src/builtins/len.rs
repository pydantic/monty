//! Implementation of the len() builtin function.

use crate::{
    args::ArgValues,
    bytecode::{CallResult, VM},
    exception_private::RunResult,
    guard,
};

/// Implementation of the len() builtin function.
///
/// Returns the length of an object (number of items in a container).
pub fn builtin_len(vm: &mut VM<'_>, args: ArgValues) -> RunResult<CallResult> {
    let value = args.get_one_arg("len", vm.heap)?;
    guard!(value, vm);
    value.py_len(vm)
}
