//! Python method calls backed by one receiver's `PyTrait` implementation.

use crate::{
    args::ArgValues,
    bytecode::{CallResult, VM},
    defer_drop,
    exception_private::{ExcType, ExcTypeExt, RunError, RunResult},
    heap::DropWithContext,
    types::PyTrait,
    value::Value,
};

#[cold]
fn wrong_args<'h>(
    receiver: &impl PyTrait<'h>,
    method: &str,
    expected: usize,
    args: ArgValues,
    vm: &mut VM<'h>,
) -> RunError {
    let name = format!("{}.{method}", receiver.py_type_name(vm));
    let count = args.count();
    let keywords = args.has_kwargs();
    args.drop_with(vm);
    if keywords {
        ExcType::type_error_no_kwargs(&name)
    } else if expected == 0 {
        ExcType::type_error_no_args(&name, count)
    } else {
        ExcType::type_error_arg_count(&name, expected, count)
    }
}

pub(crate) fn __iter__<'h>(receiver: &impl PyTrait<'h>, args: ArgValues, vm: &mut VM<'h>) -> RunResult<CallResult> {
    let ArgValues::Empty = args else {
        return Err(wrong_args(receiver, "__iter__", 0, args, vm));
    };
    receiver.py_iter(vm)
}

pub(crate) fn __repr__<'h>(receiver: &impl PyTrait<'h>, args: ArgValues, vm: &mut VM<'h>) -> RunResult<Value> {
    let ArgValues::Empty = args else {
        return Err(wrong_args(receiver, "__repr__", 0, args, vm));
    };
    receiver.py_repr(vm)
}

pub(crate) fn __getitem__<'h>(receiver: &impl PyTrait<'h>, args: ArgValues, vm: &mut VM<'h>) -> RunResult<Value> {
    let ArgValues::One(key) = args else {
        return Err(wrong_args(receiver, "__getitem__", 1, args, vm));
    };
    defer_drop!(key, vm);
    receiver.py_getitem(key, vm)
}

pub(crate) fn __eq__<'h>(receiver: &impl PyTrait<'h>, args: ArgValues, vm: &mut VM<'h>) -> RunResult<Value> {
    let ArgValues::One(other) = args else {
        return Err(wrong_args(receiver, "__eq__", 1, args, vm));
    };
    defer_drop!(other, vm);
    Ok(receiver
        .py_eq_impl(other, vm)?
        .map_or(Value::NotImplemented, Value::Bool))
}
