//! Conversions between Python special-method calls and native `PyTrait` operations.

use std::fmt;

use monty_types::{ResourceError, ResourceTracker};

use crate::{
    args::ArgValues,
    bytecode::{CallResult, VM},
    exception_private::{ExcType, ExcTypeExt, RunError, RunResult, checked_type_error},
    expressions::CmpOperator,
    heap::{DropWithContext, HeapObjectRead},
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

pub(crate) fn next(receiver: &Value, vm: &mut VM<'_>) -> RunResult<CallResult> {
    let mut iterator = receiver
        .read_heap(vm)
        .ok_or_else(|| ExcType::type_error_not_iterator(&receiver.py_type_name(vm)))?;
    iterator.py_next(vm)?.ok_or_else(ExcType::stop_iteration)
}

pub(crate) fn repr(receiver: &Value, vm: &mut VM<'_>) -> RunResult<Value> {
    let mut output = ReprWriter::new(vm.heap.tracker());
    let result = receiver.py_repr_fmt(&mut output, vm, &mut LazyHeapSet::default());
    if let Some(error) = output.error {
        return Err(error.into());
    }
    result?;
    output.buffer.finish(vm.heap)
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

// One writer spans all nested repr calls, so small containers share the same deadline cadence.
struct ReprWriter<'t> {
    buffer: StringBuilder<'t>,
    tracker: &'t ResourceTracker,
    writes: usize,
    error: Option<ResourceError>,
}

impl<'t> ReprWriter<'t> {
    fn new(tracker: &'t ResourceTracker) -> Self {
        Self {
            buffer: StringBuilder::new(tracker),
            tracker,
            writes: 0,
            error: None,
        }
    }
}

impl fmt::Write for ReprWriter<'_> {
    fn write_str(&mut self, text: &str) -> fmt::Result {
        if self.error.is_some() {
            return Err(fmt::Error);
        }
        let index = self.writes;
        self.writes = self.writes.wrapping_add(1);
        self.tracker
            .check_time_every(index)
            .and_then(|()| self.buffer.push_str(text))
            .map_err(|error| {
                self.error = Some(error);
                fmt::Error
            })
    }
}

#[cfg(test)]
mod tests {
    use std::{fmt::Write, hint::spin_loop, time::Duration};

    use monty_types::{ResourceError, ResourceLimits, ResourceTracker};

    use super::ReprWriter;

    #[test]
    fn repr_writer_polls_after_a_block_of_writes() {
        let tracker = ResourceTracker::new(ResourceLimits::default().max_feed_duration(Duration::ZERO));
        tracker.on_execution_start();
        while tracker.check_time().is_ok() {
            spin_loop();
        }
        tracker.on_execution_stop();

        let mut writer = ReprWriter::new(&tracker);
        for _ in 1..ResourceTracker::LOOP_CHECK_INTERVAL {
            writer.write_char('x').unwrap();
        }
        assert!(writer.write_char('y').is_err());
        assert!(matches!(writer.error, Some(ResourceError::Time { .. })));
        assert!(writer.write_str("z").is_err());
        assert_eq!(
            writer.buffer.finish_raw().unwrap(),
            "x".repeat(ResourceTracker::LOOP_CHECK_INTERVAL - 1)
        );
    }
}
