//! Conversions between Python special-method calls and native `PyTrait` operations.

use std::fmt;

use monty_types::{ResourceError, ResourceTracker};

use crate::{
    args::ArgValues,
    bytecode::VM,
    defer_drop,
    exception_private::{ExcType, ExcTypeExt, RunError, RunResult, checked_type_error},
    expressions::CmpOperator,
    heap::{DropWithContext, HeapObjectRead},
    py_value::PyValue,
    string_builder::StringBuilder,
    types::{
        Deque, FrozenSet, LazyHeapSet, List, NamedTuple, PyTrait, Set, Tuple, Type, TypeRef, bytes::PyBytes,
        sequence::SequenceItems, str::PyStr,
    },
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
    // CPython defines these as one-argument methods rather than slot wrappers, with their own argument errors.
    if let Some(owner) = method_owner(receiver.py_type(vm), method) {
        let name = format!("{owner}.{method}");
        return if keywords {
            ExcType::type_error_no_kwargs(&name)
        } else {
            ExcType::type_error_arg_count(&name, expected, count)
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

/// The type defining `method` as a one-argument method, for a receiver of type `ty` or a native subtype.
fn method_owner(ty: TypeRef, method: &str) -> Option<&'static str> {
    let native = ty.native()?;
    let is = |base: Type| native.mro().any(|owner| owner == base);
    match method {
        "__getitem__" if is(Type::List) => Some("list"),
        "__getitem__" | "__contains__" if is(Type::Dict) => Some("dict"),
        "__contains__" if is(Type::Set) => Some("set"),
        "__contains__" if is(Type::FrozenSet) => Some("frozenset"),
        _ => None,
    }
}

/// The ordering special methods (`__lt__`, `__le__`, `__gt__`, `__ge__`) of a native type.
pub(crate) trait Ordered<'h>: PyTrait<'h> {
    fn order(&self, other: &Value, op: CmpOperator, vm: &mut VM<'h>) -> RunResult<Value>;
}

/// The concatenation special method (`__add__`) of a native sequence.
pub(crate) trait Concat<'h>: PyTrait<'h> {
    fn concat(&self, other: &Value, vm: &mut VM<'h>) -> RunResult<Value> {
        if let Some(result) = self.py_add_impl(other, vm)? {
            Ok(result)
        } else {
            let rhs = other.py_type_name_ref(vm);
            match self.py_type(vm).native() {
                Some(Type::Bytes) => checked_type_error(vm, format_args!("can't concat {rhs} to bytes")),
                // CPython names the deque without its module here.
                Some(Type::Deque) => concat_error("deque", other, vm),
                _ => concat_error(&self.py_type_name(vm), other, vm),
            }
        }
    }
}

impl<'h> Ordered<'h> for HeapObjectRead<'h, List> {
    fn order(&self, other: &Value, op: CmpOperator, vm: &mut VM<'h>) -> RunResult<Value> {
        same_type_order(self, other.read_as(vm.heap), op, vm)
    }
}

impl<'h> Ordered<'h> for PyStr<'h> {
    fn order(&self, other: &Value, op: CmpOperator, vm: &mut VM<'h>) -> RunResult<Value> {
        same_type_order(self, Self::from_value(other, vm), op, vm)
    }
}

impl<'h> Ordered<'h> for PyBytes<'h> {
    fn order(&self, other: &Value, op: CmpOperator, vm: &mut VM<'h>) -> RunResult<Value> {
        same_type_order(self, Self::from_value(other, vm), op, vm)
    }
}

impl<'h> Ordered<'h> for HeapObjectRead<'h, Deque> {
    fn order(&self, other: &Value, op: CmpOperator, vm: &mut VM<'h>) -> RunResult<Value> {
        same_type_order(self, other.read_as(vm.heap), op, vm)
    }
}

impl<'h> Ordered<'h> for HeapObjectRead<'h, Tuple> {
    fn order(&self, other: &Value, op: CmpOperator, vm: &mut VM<'h>) -> RunResult<Value> {
        tuple_order(self.clone_value(vm.heap), other, op, vm)
    }
}

impl<'h> Ordered<'h> for HeapObjectRead<'h, NamedTuple> {
    fn order(&self, other: &Value, op: CmpOperator, vm: &mut VM<'h>) -> RunResult<Value> {
        tuple_order(self.clone_value(vm.heap), other, op, vm)
    }
}

impl<'h> Ordered<'h> for HeapObjectRead<'h, Set> {
    fn order(&self, other: &Value, op: CmpOperator, vm: &mut VM<'h>) -> RunResult<Value> {
        set_order(self, other, op, vm)
    }
}

impl<'h> Ordered<'h> for HeapObjectRead<'h, FrozenSet> {
    fn order(&self, other: &Value, op: CmpOperator, vm: &mut VM<'h>) -> RunResult<Value> {
        set_order(self, other, op, vm)
    }
}

impl<'h> Concat<'h> for HeapObjectRead<'h, List> {}
impl<'h> Concat<'h> for PyStr<'h> {}
impl<'h> Concat<'h> for PyBytes<'h> {}
impl<'h> Concat<'h> for HeapObjectRead<'h, Deque> {}

impl<'h> Concat<'h> for HeapObjectRead<'h, Tuple> {
    fn concat(&self, other: &Value, vm: &mut VM<'h>) -> RunResult<Value> {
        tuple_concat(self.clone_value(vm.heap), other, vm)
    }
}

impl<'h> Concat<'h> for HeapObjectRead<'h, NamedTuple> {
    fn concat(&self, other: &Value, vm: &mut VM<'h>) -> RunResult<Value> {
        tuple_concat(self.clone_value(vm.heap), other, vm)
    }
}

/// Orders a sequence against another of its own type; any other operand is `NotImplemented`.
fn same_type_order<'h, T: PyTrait<'h>>(
    this: &T,
    other: Option<T>,
    op: CmpOperator,
    vm: &mut VM<'h>,
) -> RunResult<Value> {
    let Some(other) = other else {
        return Ok(Value::NotImplemented);
    };
    this.py_cmp(&other, vm)?
        .test_order(op)
        .map(Value::Bool)
        .ok_or_else(|| ExcType::type_error_ordering(op.as_str(), &this.py_type_name(vm), &other.py_type_name(vm)))
}

/// Tuples and named tuples order against any tuple, as CPython's shared `tuple` slots do.
fn tuple_order(this: Value, other: &Value, op: CmpOperator, vm: &mut VM<'_>) -> RunResult<Value> {
    defer_drop!(this, vm);
    if !is_tuple(other, vm) {
        return Ok(Value::NotImplemented);
    }
    this.py_cmp(other, vm)?
        .test_order(op)
        .map(Value::Bool)
        .ok_or_else(|| ExcType::type_error_ordering(op.as_str(), &this.py_type_name(vm), &other.py_type_name(vm)))
}

/// Sets order by subset tests against another `set` or `frozenset` only; the operators also accept dict views.
fn set_order<'h>(this: &impl PyTrait<'h>, other: &Value, op: CmpOperator, vm: &mut VM<'h>) -> RunResult<Value> {
    Ok(
        if matches!(other.py_type(vm).native(), Some(Type::Set | Type::FrozenSet)) {
            this.py_cmp_op(other, op, vm)?
                .map_or(Value::NotImplemented, Value::Bool)
        } else {
            Value::NotImplemented
        },
    )
}

/// Tuples and named tuples concatenate any tuple into a plain tuple.
fn tuple_concat(this: Value, other: &Value, vm: &mut VM<'_>) -> RunResult<Value> {
    defer_drop!(this, vm);
    if is_tuple(other, vm) {
        this.py_add(other, vm)
    } else {
        concat_error("tuple", other, vm)
    }
}

fn concat_error(lhs: &str, other: &Value, vm: &VM<'_>) -> RunResult<Value> {
    let rhs = other.py_type_name_ref(vm);
    checked_type_error(vm, format_args!("can only concatenate {lhs} (not \"{rhs}\") to {lhs}"))
}

fn is_tuple(value: &Value, vm: &VM<'_>) -> bool {
    value
        .ref_id()
        .is_some_and(|id| SequenceItems::from_tuple(vm.heap.get(id)).is_some())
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
    repr_with(vm, |output, vm, heap_ids| receiver.py_repr_fmt(output, vm, heap_ids))
}

/// Formats a repr into a tracked buffer, polling the deadline as it writes.
pub(crate) fn repr_with<'h>(
    vm: &mut VM<'h>,
    format: impl FnOnce(&mut ReprWriter<'_>, &mut VM<'h>, &mut LazyHeapSet) -> RunResult<()>,
) -> RunResult<Value> {
    let tracker = vm.heap.tracker();
    let mut output = ReprWriter::new(tracker);
    let result = format(&mut output, vm, &mut LazyHeapSet::default());
    if let Some(error) = output.error {
        return Err(error.into());
    }
    result?;
    output.buffer.finish(vm.heap)
}

/// Reports the first unhashable item, as `hash()` does, rather than the container holding it.
pub(crate) fn hash<'h>(receiver: &PyValue<'h>, vm: &mut VM<'h>) -> RunResult<Value> {
    let hash = match receiver {
        PyValue::Tuple(tuple) => tuple.hash_or_culprit(vm)?,
        PyValue::NamedTuple(tuple) => tuple.hash_or_culprit(vm)?,
        other => other.py_hash(vm)?.ok_or_else(|| other.py_type_name(vm).into_owned()),
    };
    hash.map(|hash| Value::Int(hash.raw().cast_signed()))
        .map_err(|culprit| ExcType::type_error_unhashable(&culprit))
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

pub(crate) fn not_equal<'h>(receiver: &impl PyTrait<'h>, other: &Value, vm: &mut VM<'h>) -> RunResult<Value> {
    Ok(receiver
        .py_eq_impl(other, vm)?
        .map_or(Value::NotImplemented, |equal| Value::Bool(!equal)))
}

pub(crate) fn index<'h>(receiver: &impl PyTrait<'h>, vm: &mut VM<'h>) -> RunResult<Value> {
    receiver
        .py_index_impl(vm)?
        .ok_or_else(|| ExcType::type_error_not_integer(&receiver.py_type_name(vm)))
}

pub(crate) fn order<'h>(
    receiver: &impl Ordered<'h>,
    other: &Value,
    op: CmpOperator,
    vm: &mut VM<'h>,
) -> RunResult<Value> {
    receiver.order(other, op, vm)
}

pub(crate) fn add<'h>(receiver: &impl Concat<'h>, other: &Value, vm: &mut VM<'h>) -> RunResult<Value> {
    receiver.concat(other, vm)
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
pub(crate) struct ReprWriter<'t> {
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
