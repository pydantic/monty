//! Implementation of the chr() builtin function.

use crate::{
    args::{ArgValues, One},
    bytecode::VM,
    exception_private::{ExcType, ExcTypeExt, RunResult},
    value::Value,
};

/// Returns the character at an `__index__`-compatible Unicode code point.
pub fn builtin_chr(vm: &mut VM<'_>, args: ArgValues) -> RunResult<Value> {
    args.bind_pos("chr", vm, |One(value), vm| {
        let index = value.saturating_index(vm)?;
        if let Some(character) = u32::try_from(index).ok().and_then(char::from_u32) {
            Ok(Value::from_char(character, vm.heap))
        } else {
            Err(ExcType::value_error("chr() arg not in range(0x110000)"))
        }
    })
}
