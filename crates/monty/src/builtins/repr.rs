//! Implementation of the repr() builtin function.

use crate::{
    args::{ArgValues, One},
    bytecode::VM,
    exception_private::RunResult,
    types::PyTrait,
    value::Value,
};

/// Implementation of the repr() builtin function.
///
/// Returns a string containing a printable representation of an object.
/// `py_repr` already yields a heap `str` `Value`, so it is returned as-is
/// without an intermediate `String` round-trip.
pub fn builtin_repr(vm: &mut VM<'_>, args: ArgValues) -> RunResult<Value> {
    args.bind_pos("repr", vm, |One(value), vm| value.py_repr(vm))
}
