//! Implementation of the `ascii()` builtin function.

use std::fmt::Write as _;

use monty_types::ResourceTracker;

use crate::{
    args::{ArgValues, One},
    bytecode::VM,
    exception_private::RunResult,
    heap::DropGuard,
    string_builder::StringBuilder,
    types::PyTrait,
    value::Value,
};

/// Implementation of `ascii(object, /)`.
///
/// Like `repr()`, returns a string containing a printable representation of an
/// object, but escapes non-ASCII characters using `\x`, `\u`, or `\U` escapes.
pub fn builtin_ascii(vm: &mut VM<'_>, args: ArgValues) -> RunResult<Value> {
    args.reject_kwargs("ascii", vm.heap)?
        .bind_pos("ascii", vm, |One(value), vm| {
            let mut repr_guard = DropGuard::new(value.py_repr(vm)?, vm);
            let (repr_val, vm) = repr_guard.as_parts();
            let text = repr_val.as_str(vm).expect("py_repr returns a str Value");
            if text.is_ascii() {
                Ok(repr_guard.into_inner())
            } else {
                Ok(Value::from_str(escape_non_ascii(text, vm.heap.tracker())?, vm.heap))
            }
        })
}

/// Escapes non-ASCII characters in `text` into `\xNN`, `\uNNNN`, or `\UNNNNNNNN` sequences.
pub(crate) fn escape_non_ascii(text: &str, tracker: &ResourceTracker) -> RunResult<String> {
    let mut escaped = StringBuilder::with_capacity(text.len(), tracker)?;
    for (index, character) in text.chars().enumerate() {
        tracker.check_time_every(index)?;
        if character.is_ascii() {
            escaped.push(character)?;
        } else {
            let code = u32::from(character);
            let result = if code <= 0xff {
                write!(escaped, "\\x{code:02x}")
            } else if code <= 0xffff {
                write!(escaped, "\\u{code:04x}")
            } else {
                write!(escaped, "\\U{code:08x}")
            };
            if result.is_err() {
                break;
            }
        }
    }
    escaped.finish_raw()
}
