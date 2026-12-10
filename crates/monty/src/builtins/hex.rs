//! Implementation of the hex() builtin function.

use crate::{
    args::ArgValues, bytecode::VM, defer_drop, exception_private::RunResult, types::long_int::PyInt, value::Value,
};

/// Converts an integer or `__index__` result to a hexadecimal string prefixed with `0x`.
pub fn builtin_hex(vm: &mut VM<'_>, args: ArgValues) -> RunResult<Value> {
    let value = args.get_one_arg("hex", vm.heap)?;
    defer_drop!(value, vm);
    let integer = value
        .py_index(vm)?
        .into_view::<PyInt>(vm)
        .expect("py_index returned an integer");
    defer_drop!(integer, vm);
    Ok(Value::from_str(integer.radix_repr(16, vm), vm.heap))
}
