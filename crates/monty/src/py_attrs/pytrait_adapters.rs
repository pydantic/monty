//! Conversions between Python special-method calls and native `PyTrait` operations.

use crate::{
    args::ArgValues,
    bytecode::{CallResult, VM},
    exception_private::{ExcType, ExcTypeExt, RunError, RunResult, checked_type_error},
    heap::{DropWithContext, HeapObjectRead},
    types::{PyTrait, Type},
    value::Value,
};

#[cold]
pub(crate) fn wrong_args<'h>(
    receiver: &impl PyTrait<'h>,
    method: &str,
    expected: usize,
    args: ArgValues,
    vm: &mut VM<'h>,
) -> RunError {
    let count = args.count();
    let keywords = args.has_kwargs();
    args.drop_with(vm);
    // CPython exposes list.__getitem__ as a method descriptor with its own argument errors.
    if method == "__getitem__" && receiver.py_type(vm) == Type::List {
        return if keywords {
            ExcType::type_error_no_kwargs("list.__getitem__")
        } else {
            ExcType::type_error_arg_count("list.__getitem__", expected, count)
        };
    }
    if keywords {
        ExcType::type_error_no_kwargs(&format!("wrapper {method}"))
    } else if expected == 2 {
        ExcType::type_error_arg_count(method, expected, count)
    } else {
        let noun = if expected == 1 { "argument" } else { "arguments" };
        ExcType::type_error(format!("expected {expected} {noun}, got {count}"))
    }
}

pub(crate) fn length<'h>(receiver: &impl PyTrait<'h>, vm: &mut VM<'h>) -> RunResult<Value> {
    receiver
        .py_len_impl_sync(vm)?
        .map(Value::Int)
        .ok_or_else(|| ExcType::type_error_no_len(&receiver.py_type_name(vm)))
}

pub(crate) fn next(receiver: &Value, vm: &mut VM<'_>) -> RunResult<CallResult> {
    let mut iterator = receiver
        .read_heap(vm)
        .ok_or_else(|| ExcType::type_error_not_iterator(&receiver.py_type_name(vm)))?;
    iterator.py_next(vm)?.ok_or_else(ExcType::stop_iteration)
}

pub(crate) fn repr(receiver: &Value, vm: &mut VM<'_>) -> RunResult<Value> {
    receiver.py_repr(vm)
}

pub(crate) fn hash<'h>(receiver: &impl PyTrait<'h>, vm: &mut VM<'h>) -> RunResult<Value> {
    receiver
        .py_hash(vm)?
        .map(|hash| Value::Int(hash.raw().cast_signed()))
        .ok_or_else(|| ExcType::type_error_unhashable(&receiver.py_type_name(vm)))
}

pub(crate) fn contains<'h>(receiver: &impl PyTrait<'h>, item: &Value, vm: &mut VM<'h>) -> RunResult<Value> {
    receiver
        .py_contains_impl(item, vm)?
        .map(Value::Bool)
        .ok_or_else(|| ExcType::type_error_not_iterable(&receiver.py_type_name(vm)))
}

pub(crate) fn add<'h>(receiver: &impl PyTrait<'h>, other: &Value, vm: &mut VM<'h>) -> RunResult<Value> {
    if let Some(result) = receiver.py_add_impl(other, vm)? {
        Ok(result)
    } else {
        let lhs = receiver.py_type_name(vm);
        let rhs = other.py_type_name_ref(vm);
        checked_type_error(vm, format_args!("can only concatenate {lhs} (not \"{rhs}\") to {lhs}"))
    }
}

pub(crate) fn repeat(result: Option<Value>, count: &Value, vm: &VM<'_>) -> RunResult<Value> {
    match result {
        Some(result) => Ok(result),
        None => invalid_repeat_count(count, vm),
    }
}

fn invalid_repeat_count(count: &Value, vm: &VM<'_>) -> RunResult<Value> {
    let name = count.py_type_name_ref(vm);
    checked_type_error(vm, format_args!("'{name}' object cannot be interpreted as an integer"))
}

pub(crate) fn inplace_add<'h, T>(
    receiver: &mut HeapObjectRead<'h, T>,
    other: &Value,
    vm: &mut VM<'h>,
) -> RunResult<Value>
where
    HeapObjectRead<'h, T>: PyTrait<'h>,
{
    Ok(if receiver.py_iadd_impl(other, vm)? {
        receiver.clone_value(vm.heap)
    } else {
        Value::NotImplemented
    })
}

pub(crate) fn inplace_repeat<'h, T>(
    receiver: &mut HeapObjectRead<'h, T>,
    count: &Value,
    vm: &mut VM<'h>,
) -> RunResult<Value>
where
    HeapObjectRead<'h, T>: PyTrait<'h>,
{
    if receiver.py_imul_impl(count, vm)? {
        Ok(receiver.clone_value(vm.heap))
    } else {
        invalid_repeat_count(count, vm)
    }
}
