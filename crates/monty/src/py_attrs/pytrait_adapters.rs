//! Conversions between Python special-method calls and native `PyTrait` operations.

use crate::{
    args::ArgValues,
    bytecode::VM,
    exception_private::{ExcType, ExcTypeExt, RunError, RunResult},
    expressions::CmpOperator,
    heap::{DropWithContext, HeapObjectRead},
    py_value::PyValue,
    string_builder::StringBuilder,
    types::{LazyHeapSet, List, PyTrait, Type, str::PyStr},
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

/// Sequence ordering accepts a second receiver of the same native type.
pub(crate) trait Sequence<'h>: PyTrait<'h> + Sized {
    fn operand(value: &Value, vm: &VM<'h>) -> Option<Self>;
}

impl<'h> Sequence<'h> for HeapObjectRead<'h, List> {
    fn operand(value: &Value, vm: &VM<'h>) -> Option<Self> {
        value.read_as(vm.heap)
    }
}

impl<'h> Sequence<'h> for PyStr<'h> {
    fn operand(value: &Value, vm: &VM<'h>) -> Option<Self> {
        Self::from_value(value, vm)
    }
}

pub(crate) fn length<'h>(receiver: &impl PyTrait<'h>, vm: &VM<'h>) -> RunResult<Value> {
    let len = receiver
        .py_len(vm)?
        .ok_or_else(|| ExcType::type_error_no_len(&receiver.py_type_name(vm)))?;
    i64::try_from(len)
        .map(Value::Int)
        .map_err(|_| ExcType::overflow_c_ssize_t())
}

pub(crate) fn repr<'h>(receiver: &PyValue<'h>, vm: &mut VM<'h>) -> RunResult<Value> {
    let mut output = StringBuilder::new(vm.heap.tracker());
    let result = receiver.py_repr_fmt(&mut output, vm, &mut LazyHeapSet::default());
    let output = output.finish_raw()?;
    result?;
    Ok(Value::from_str(output, vm.heap))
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

pub(crate) fn equal<'h>(receiver: &impl PyTrait<'h>, other: &Value, vm: &mut VM<'h>) -> RunResult<Value> {
    Ok(receiver
        .py_eq_impl(other, vm)?
        .map_or(Value::NotImplemented, Value::Bool))
}

pub(crate) fn order<'h, S: Sequence<'h>>(
    receiver: &S,
    other: &Value,
    op: CmpOperator,
    vm: &mut VM<'h>,
) -> RunResult<Value> {
    let Some(other) = S::operand(other, vm) else {
        return Ok(Value::NotImplemented);
    };
    receiver
        .py_cmp(&other, vm)?
        .test_order(op)
        .map(Value::Bool)
        .ok_or_else(|| ExcType::type_error_ordering(op.as_str(), &receiver.py_type_name(vm), &other.py_type_name(vm)))
}

pub(crate) fn add<'h>(receiver: &impl Sequence<'h>, other: &Value, vm: &mut VM<'h>) -> RunResult<Value> {
    receiver.py_add_impl(other, vm)?.ok_or_else(|| {
        ExcType::binary_type_error(
            "+",
            receiver.py_type(vm),
            receiver.py_type_name(vm),
            other.py_type_name(vm),
        )
    })
}

pub(crate) fn repeat(result: Option<Value>, count: &Value, vm: &VM<'_>) -> RunResult<Value> {
    result.ok_or_else(|| ExcType::type_error_not_integer(&count.py_type_name(vm)))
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
        Err(ExcType::type_error_not_integer(&count.py_type_name(vm)))
    }
}
