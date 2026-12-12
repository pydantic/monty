//! Implementation of the ord() builtin function.

use crate::{
    args::ArgValues,
    bytecode::VM,
    defer_drop,
    exception_private::{ExcType, ExcTypeExt, RunError, RunResult},
    py_value::PyValue,
    value::Value,
};

/// Implementation of the ord() builtin function.
///
/// Returns the Unicode code point of a one-character string, or the value of a one-byte `bytes`.
pub fn builtin_ord(vm: &mut VM<'_>, args: ArgValues) -> RunResult<Value> {
    let value = args.get_one_arg("ord", vm.heap)?;
    defer_drop!(value, vm);

    match value.py_value(vm) {
        PyValue::Str(string) => {
            let s = string.as_str(vm);
            let mut chars = s.chars();
            match (chars.next(), chars.next()) {
                (Some(c), None) => Ok(Value::Int(i64::from(u32::from(c)))),
                _ => Err(length_error(s.chars().count())),
            }
        }
        _ if let Some(bytes) = value.as_buffer(vm) => match bytes {
            [byte] => Ok(Value::Int(i64::from(*byte))),
            other => Err(length_error(other.len())),
        },
        _ => Err(ExcType::type_error(format!(
            "ord() expected string of length 1, but {} found",
            value.py_type_name(vm)
        ))),
    }
}

/// The error for a `str` or `bytes` argument that is not exactly one character long.
fn length_error(len: usize) -> RunError {
    ExcType::type_error(format!("ord() expected a character, but string of length {len} found"))
}
