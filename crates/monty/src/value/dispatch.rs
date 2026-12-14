//! Protocol dispatch for heap readers, including retained iterators.

use std::{
    borrow::Cow,
    fmt::{self, Write},
};

use num_bigint::BigInt;

use crate::{
    args::ArgValues,
    asyncio::TaskFutureState,
    bytecode::{CallResult, VM},
    exception_private::{ExcType, ExcTypeExt, RunResult},
    expressions::CmpOperator,
    hash::{HashValue, identity_hash},
    heap::{DropWithContext, Heap, HeapId, HeapReadOutput},
    modules::{asyncio::task_call_method, collections::defaultdict::defaultdict_missing},
    types::{
        LazyHeapSet, LongInt, PyTrait, Type, TypeRef,
        bytes::PyBytes,
        file::unloaded_iteration_error,
        long_int::PyIntRead,
        py_trait::PyObjectIdentity,
        str::{PyStr, string_repr_fmt},
    },
    value::Value,
};

impl<'h> HeapReadOutput<'h> {
    /// Borrows an iterator whose advancement never calls Python or suspends.
    /// Select this path before consuming anything; other sources must use a continuation.
    pub(crate) fn native_iterator(value: &Value, vm: &VM<'h>) -> Option<Self> {
        value.read_heap(vm).filter(|source| {
            matches!(
                source,
                HeapReadOutput::ListIterator(_)
                    | HeapReadOutput::DequeIterator(_)
                    | HeapReadOutput::TupleIterator(_)
                    | HeapReadOutput::StringIterator(_)
                    | HeapReadOutput::BytesIterator(_)
                    | HeapReadOutput::RangeIterator(_)
                    | HeapReadOutput::DictKeyIterator(_)
                    | HeapReadOutput::DictItemIterator(_)
                    | HeapReadOutput::DictValueIterator(_)
                    | HeapReadOutput::SetIterator(_)
            )
        })
    }

    /// Completes advancement for a native consumer that cannot retain a continuation.
    pub(crate) fn next_sync(&mut self, vm: &mut VM<'h>) -> RunResult<Option<Value>> {
        if let Self::OpenFile(file) = self
            && file.needs_buffer_load(vm)
        {
            return Err(unloaded_iteration_error(file.get(vm.heap).file_type()));
        }
        let result = match self.py_next(vm) {
            Ok(Some(CallResult::Value(value))) => return Ok(Some(value)),
            Ok(None) => return Ok(None),
            Ok(Some(call)) => call.require_synchronous(vm),
            Err(error) => Err(error),
        };
        match result {
            Err(error) if error.is_stop_iteration() => Ok(None),
            result => result.map(Some),
        }
    }

    /// Includes the mutating `defaultdict.__missing__` path outside `PyTrait`.
    pub(crate) fn subscript(self, key: &Value, vm: &mut VM<'h>) -> RunResult<Value> {
        match self {
            Self::Dict(mut dict) if dict.get(vm.heap).is_defaultdict() => match dict.dict_get(key, vm)? {
                Some(value) => Ok(value),
                None => defaultdict_missing(&mut dict, key, vm),
            },
            value => {
                dispatch_heap!(value, |obj| obj.py_getitem(key, vm), {
                    _ => Err(ExcType::type_error_not_sub(&value.py_type_name(vm))),
                })
            }
        }
    }

    fn repr_inner(self, f: &mut impl Write, vm: &mut VM<'h>, heap_ids: &mut LazyHeapSet) -> RunResult<()> {
        dispatch_heap!(self, |value| value.py_repr_fmt(f, vm, heap_ids), {
            Self::Cell(cell) => Ok(write!(f, "<cell: {} object>", cell.get(vm.heap).0.py_type_name(vm))?),
            Self::Exception(e) => e.py_repr_fmt(f, vm, heap_ids),
            Self::Module(m) => Ok(f.write_str(&m.get(vm.heap).repr(vm.interns))?),
            Self::Coroutine(coro) => {
                let func = vm.interns.get_function(coro.get(vm.heap).func_id);
                let identity = coro.py_identity().encoded();
                Ok(write!(f, "<coroutine object {} at 0x{identity:x}>", func.qualname().render(vm.interns))?)
            }
            Self::GatherFuture(gather) => Ok(write!(f, "<gather({})>", gather.get(vm.heap).item_count())?),
            Self::ExternalFuture(fut) => Ok(write!(f, "<coroutine external_future({})>", fut.get(vm.heap).call_id.raw())?),
            Self::Task(task) => {
                let task = task.get(vm.heap);
                let status = match &task.state {
                    TaskFutureState::Pending => "pending",
                    TaskFutureState::Completed(_) => "finished",
                    TaskFutureState::Failed(_) => "finished",
                };
                write!(f, "<Task {status} name=")?;
                string_repr_fmt(&task.name, f)?;
                Ok(f.write_str(">")?)
            }
            Self::WaitFuture(_) => Ok(f.write_str("<coroutine object wait>")?),
        })
    }

    pub(super) fn py_matmul_impl(self, other: &Value, vm: &mut VM<'h>) -> RunResult<Option<Value>> {
        dispatch_heap!(self, |value| value.py_matmul_impl(other, vm), else Ok(None))
    }

    pub(super) fn py_rmatmul_impl(self, other: &Value, vm: &mut VM<'h>) -> RunResult<Option<Value>> {
        dispatch_heap!(self, |value| value.py_rmatmul_impl(other, vm), else Ok(None))
    }

    pub(crate) fn py_call(&mut self, args: ArgValues, vm: &mut VM<'h>) -> RunResult<CallResult> {
        heap_objects!(
            self,
            |value| value.py_call(args, vm),
            else {
                args.drop_with(vm);
                Err(ExcType::type_error_not_callable_object(&self.py_type_name(vm)))
            }
        )
    }

    pub(crate) fn py_is_iterator(&self, vm: &VM<'h>) -> bool {
        match self {
            // A user-defined class is an iterator only if it defines `__next__`.
            Self::Instance(inst) => inst.py_is_iterator(vm),
            // Every built-in iterator is identified by its type, so there is no
            // list to keep in step with new iterator types here.
            other => other.py_type(vm).is_iterator(),
        }
    }

    pub(super) fn py_is_iterable(self, vm: &VM<'h>) -> bool {
        dispatch_heap!(self, |value| value.py_is_iterable(vm), else false)
    }

    pub(crate) fn py_is_context_manager(&self, vm: &VM<'h>) -> bool {
        // A real __enter__ may raise AttributeError; check protocol support before calling it.
        heap_objects!(self, |value| value.py_is_context_manager(vm), else false)
    }

    pub(crate) fn py_enter(&mut self, vm: &mut VM<'h>) -> RunResult<CallResult> {
        heap_objects!(
            self,
            |value| value.py_enter(vm),
            else { Err(ExcType::attribute_error(self.py_type_name(vm), "__enter__")) }
        )
    }

    pub(crate) fn py_exit(&mut self, vm: &mut VM<'h>, exc: Option<HeapId>) -> RunResult<CallResult> {
        heap_objects!(
            self,
            |value| value.py_exit(vm, exc),
            else { Err(ExcType::attribute_error(self.py_type_name(vm), "__exit__")) }
        )
    }

    pub(super) fn py_iadd_impl(self, other: &Value, vm: &mut VM<'h>) -> RunResult<bool> {
        dispatch_heap!(self, |value| value.py_iadd_impl(other, vm), else Ok(false))
    }

    pub(super) fn py_imul_impl(self, other: &Value, vm: &mut VM<'h>) -> RunResult<bool> {
        dispatch_heap!(self, |value| value.py_imul_impl(other, vm), else Ok(false))
    }

    pub(super) fn py_ixor_impl(self, other: &Value, vm: &mut VM<'h>) -> RunResult<bool> {
        dispatch_heap!(self, |value| value.py_ixor_impl(other, vm), else Ok(false))
    }

    pub(super) fn py_isub_impl(self, other: &Value, vm: &mut VM<'h>) -> RunResult<bool> {
        dispatch_heap!(self, |value| value.py_isub_impl(other, vm), else Ok(false))
    }

    pub(super) fn py_iand_impl(self, other: &Value, vm: &mut VM<'h>) -> RunResult<bool> {
        dispatch_heap!(self, |value| value.py_iand_impl(other, vm), else Ok(false))
    }

    pub(super) fn py_ior_impl(self, other: &Value, vm: &mut VM<'h>) -> RunResult<bool> {
        dispatch_heap!(self, |value| value.py_ior_impl(other, vm), else Ok(false))
    }

    pub(super) fn py_cmp_op(self, other: &Value, op: CmpOperator, vm: &mut VM<'h>) -> RunResult<Option<bool>> {
        dispatch_heap!(self, |value| value.py_cmp_op(other, op, vm), else Ok(None))
    }

    pub(super) fn py_setitem(self, key: Value, value: Value, vm: &mut VM<'h>) -> RunResult<()> {
        dispatch_heap!(
            self,
            |item| item.py_setitem(key, value, vm),
            else {
                key.drop_with(vm);
                value.drop_with(vm);
                Err(ExcType::type_error_not_sub_assignment(
                    &self.py_type_name(vm),
                ))
            }
        )
    }

    pub(super) fn py_delitem(self, owner: &Value, key: Value, vm: &mut VM<'h>) -> RunResult<()> {
        dispatch_heap!(
            self,
            |item| item.py_delitem(key, vm),
            else {
                key.drop_with(vm);
                Err(owner.unsupported_delitem(vm))
            }
        )
    }

    pub(super) fn py_set_attr(self, name: &PyStr<'h>, value: Value, vm: &mut VM<'h>) -> RunResult<()> {
        if let Self::Module(module) = self {
            return module.py_set_attr(name, value, vm);
        }
        dispatch_heap!(
            self,
            |item| item.py_set_attr(name, value, vm),
            else {
                value.drop_with(vm);
                let type_name = self.py_type_name(vm);
                Err(ExcType::attribute_error_no_setattr(
                    &type_name,
                    name.as_str(vm),
                ))
            }
        )
    }

    pub(super) fn py_getattr(self, attr: &PyStr<'h>, vm: &mut VM<'h>) -> RunResult<Option<CallResult>> {
        dispatch_heap!(
            self,
            |value| value.py_getattr(attr, vm),
            else {
                match self {
                    Self::Module(m) => Ok(m.py_getattr(attr, vm)),
                    Self::Exception(e) => Ok(e.py_getattr(attr, vm)),
                    _ => Ok(None),
                }
            }
        )
    }

    pub(crate) fn py_hash(self, vm: &mut VM<'h>) -> RunResult<Option<HashValue>> {
        dispatch_heap!(self, |value| value.py_hash(vm), {
            Self::Cell(value) => Ok(Some(identity_hash(value.id()))),
            Self::Module(value) => Ok(Some(identity_hash(value.id()))),
            Self::Task(value) => Ok(Some(identity_hash(value.id()))),
            Self::GatherFuture(value) => Ok(Some(identity_hash(value.id()))),
            Self::ExternalFuture(value) => Ok(Some(identity_hash(value.id()))),
            _ => Ok(None),
        })
    }

    pub(crate) fn py_iter(self, vm: &mut VM<'h>) -> RunResult<CallResult> {
        dispatch_heap!(self, |value| value.py_iter(vm),
            else Err(ExcType::type_error_not_iterable(&self.py_type_name(vm))))
    }

    pub(crate) fn py_next(&mut self, vm: &mut VM<'h>) -> RunResult<Option<CallResult>> {
        heap_objects!(self, |value| value.py_next(vm),
            else Err(ExcType::type_error_not_iterator(&self.py_type_name(vm))))
    }

    pub(crate) fn py_type(&self, vm: &VM<'h>) -> TypeRef {
        heap_objects!(self, |value| value.py_type(vm), {
            Self::Str(_) => Type::Str.into(),
            Self::Bytes(_) => Type::Bytes.into(),
            Self::LongInt(_) => Type::Int.into(),
            Self::Cell(_) => Type::Cell.into(),
            Self::Exception(e) => e.py_type(vm),
            Self::Module(_) => Type::Module.into(),
            Self::Coroutine(_) | Self::GatherFuture(_) | Self::ExternalFuture(_) => Type::Coroutine.into(),
            Self::Task(_) => Type::Task.into(),
            Self::WaitFuture(_) => Type::Coroutine.into(),
        })
    }

    pub(crate) fn py_type_name(&self, vm: &VM<'h>) -> Cow<'h, str> {
        heap_objects!(self, |value| value.py_type_name(vm), else self.py_type(vm).name(vm.heap, vm.interns))
    }

    pub(super) fn py_bool(self, vm: &mut VM<'h>) -> RunResult<bool> {
        dispatch_heap!(self, |obj| obj.py_bool(vm), {_ => Ok(true)})
    }

    pub(super) fn py_repr_fmt(self, f: &mut impl Write, vm: &mut VM<'h>, heap_ids: &mut LazyHeapSet) -> RunResult<()> {
        if matches!(self, Self::LongInt(_) | Self::Str(_) | Self::Bytes(_)) {
            return self.repr_inner(f, vm, heap_ids);
        }
        let id = self.id();
        if heap_ids.contains(&id) {
            Ok(f.write_str(match self {
                Self::List(_) | Self::Deque(_) => "[...]",
                Self::Tuple(_) => "(...)",
                Self::Dict(_) => "{...}",
                _ => "...",
            })?)
        } else if matches!(self, Self::Instance(_)) {
            // Dataclass reprs track cycles. User __repr__ recurses until the VM's guard raises.
            self.repr_inner(f, vm, heap_ids)
        } else {
            heap_ids.insert(id);
            let result = self.repr_inner(f, vm, heap_ids);
            heap_ids.remove(&id);
            result
        }
    }

    pub(super) fn py_str(self, owner: &Value, vm: &mut VM<'h>) -> RunResult<Value> {
        dispatch_heap!(self, |value| value.py_str(vm), {
            Self::Exception(value) => value.py_str(vm),
            _ => owner.py_repr(vm),
        })
    }

    pub(super) fn call_dynamic_attr(self, vm: &mut VM<'h>, attr: &PyStr<'h>, args: ArgValues) -> RunResult<CallResult> {
        dispatch_heap!(self, |obj| obj.py_call_attr(vm, attr, args), {
            Self::Module(value) => value.py_call_attr(vm, attr, args),
            Self::Exception(value) => value.py_call_attr(vm, attr, args),
            Self::Task(value) => task_call_method(&value, attr, args, vm),
            _ => {
                args.drop_with(vm);
                Err(ExcType::attribute_error(self.py_type_name(vm), attr.as_str(vm)))
            }
        })
    }

    pub(super) fn py_eq_impl(self, other: &Value, vm: &mut VM<'h>) -> RunResult<Option<bool>> {
        dispatch_heap!(self, |value| value.py_eq_impl(other, vm), {
            _ => Ok(None),
        })
    }
}

/// Borrowed integer payload used to format a Python `id()` in callable reprs.
pub(super) enum PythonIdDisplay<'a> {
    Int(i64),
    LongInt(&'a BigInt),
}

impl<'a> PythonIdDisplay<'a> {
    /// Extracts the integer payload returned by the structural identity encoder.
    pub(super) fn new(value: &'a Value, heap: &'a Heap) -> Self {
        match value {
            Value::Int(value) => Self::Int(*value),
            _ => Self::LongInt(
                value
                    .get_as::<LongInt>(heap)
                    .expect("identity values are integers")
                    .inner(),
            ),
        }
    }
}

impl fmt::LowerHex for PythonIdDisplay<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Int(value) => fmt::LowerHex::fmt(value, f),
            Self::LongInt(value) => fmt::LowerHex::fmt(value, f),
        }
    }
}
