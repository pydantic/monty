//! Implementation of the hex() builtin function.

use crate::{args::ArgValues, bytecode::VM, defer_drop, exception_private::RunResult, py_value::PyValue, value::Value};

/// Converts an integer or `__index__` result to a hexadecimal string prefixed with `0x`.
pub fn builtin_hex(vm: &mut VM<'_>, args: ArgValues) -> RunResult<Value> {
    defer_drop!(let value = args.get_one_arg("hex", vm.heap)?, vm);
    defer_drop!(let index = value.py_index_sync(vm)?, vm);

    let PyValue::Int(integer) = index.py_value(vm) else {
        unreachable!("py_index returned an integer");
    };
    Ok(Value::from_str(integer.radix_repr(16, vm), vm.heap))
}
