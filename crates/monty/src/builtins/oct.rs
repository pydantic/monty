//! Implementation of the oct() builtin function.

use crate::{args::ArgValues, bytecode::VM, exception_private::RunResult, guard, py_value::PyValue, value::Value};

/// Converts an integer or `__index__` result to an octal string prefixed with `0o`.
pub fn builtin_oct(vm: &mut VM<'_>, args: ArgValues) -> RunResult<Value> {
    let value = args.get_one_arg("oct", vm.heap)?;
    guard!(value, vm);
    let index = value.py_index_sync(vm)?;
    guard!(index, vm);

    let PyValue::Int(integer) = index.py_value(vm) else {
        unreachable!("py_index returned an integer");
    };
    Ok(Value::from_str(integer.radix_repr(8, vm), vm.heap))
}
