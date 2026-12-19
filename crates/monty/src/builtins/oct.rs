//! Implementation of the oct() builtin function.

use crate::{args::ArgValues, bytecode::VM, defer_drop, exception_private::RunResult, value::Value};

/// Converts an integer or `__index__` result to an octal string prefixed with `0o`.
pub fn builtin_oct(vm: &mut VM<'_>, args: ArgValues) -> RunResult<Value> {
    let value = args.get_one_arg("oct", vm.heap)?;
    defer_drop!(value, vm);
    let integer = value.py_index_sync(vm)?;
    defer_drop!(integer, vm);
    Ok(Value::from_str(integer.radix_repr(8, vm), vm.heap))
}
