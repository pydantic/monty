//! Implementation of the len() builtin function.

use crate::{
    args::{ArgValues, One},
    bytecode::VM,
    exception_private::{ExcType, ExcTypeExt, RunResult},
    types::PyTrait,
    value::Value,
};

/// Implementation of the len() builtin function.
///
/// Returns the length of an object (number of items in a container).
pub fn builtin_len(vm: &mut VM<'_>, args: ArgValues) -> RunResult<Value> {
    args.bind_pos("len", vm, |One(value), vm| {
        if let Some(len) = value.py_len(vm)? {
            Ok(Value::Int(
                i64::try_from(len).map_err(|_| ExcType::overflow_c_ssize_t())?,
            ))
        } else {
            let type_name = value.py_type_name(vm);
            Err(ExcType::type_error_no_len(&type_name))
        }
    })
}
