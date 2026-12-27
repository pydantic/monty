//! Scoped Python values with storage differences hidden from operation dispatch.
//!
//! Protocol dispatch converts heap reads to this view without copying their payloads.

use std::{
    borrow::Cow,
    fmt::{self, Write},
};

use num_bigint::BigInt;

use crate::{
    annotations,
    args::ArgValues,
    asyncio::TaskFutureState,
    builtins::{Builtins, object::PyObject},
    bytecode::{CallResult, VM},
    comparison::{Number, RichCompareOp},
    defer_drop,
    exception_private::{ExcType, ExcTypeExt, RunError, RunResult, SimpleException},
    fstring::FormatFloat,
    hash::{HashValue, identity_hash},
    heap::{DropWithContext, Heap, HeapId, HeapObjectRead, HeapReadOutput, HeapReader},
    heap_data::heap_payloads,
    identity::Identity,
    intern::{FunctionId, StaticStrings},
    modules::{ModuleFunctions, collections::defaultdict::defaultdict_missing},
    py_attrs::NativeMethod,
    types::{
        GenericAlias, LazyHeapSet, LongInt, Property, PyTrait, Type, TypeRef, Union,
        bytes::PyBytes,
        file::unloaded_iteration_error,
        long_int::{PyInt, arithmetic::float_binary, is_int_numeric_member},
        numeric::{round_digits, round_float},
        py_trait::PyObjectIdentity,
        str::{PyStr, string_repr_fmt},
    },
    value::{Marker, Value, float_divmod_tuple, float_pow_value, py_float_divmod, py_float_mod},
};

/// Projects an existing heap handle from a logical value without acquiring another reader.
pub(crate) trait PyValuePayload<'h>: Sized {
    fn from_py_value<'a>(value: &'a mut PyValue<'h>) -> Option<&'a mut HeapObjectRead<'h, Self>>;
}

/// Normalizes multi-representation scalars and keeps every other heap type flat.
macro_rules! define_py_value {
    (@view $variant:ident, $view:ident::$kind:ident, $payload:ty) => {
        impl<'h> PyValuePayload<'h> for $payload {
            fn from_py_value<'a>(value: &'a mut PyValue<'h>) -> Option<&'a mut HeapObjectRead<'h, Self>> {
                match value {
                    PyValue::$variant($view::$kind(value)) => Some(value),
                    _ => None,
                }
            }
        }
    };
    (@collect [$($variant:ident($payload:ty),)*]) => {
        /// A scoped Python-type view retaining the original object's identity.
        /// Drop it before releasing the owning `Value`, so no heap reader survives cleanup.
        pub(crate) enum PyValue<'h> {
            Str(PyStr<'h>),
            Bytes(PyBytes<'h>),
            Int(PyInt<'h>),
            Object(PyObject<'h>),
            Undefined,
            Ellipsis,
            NotImplemented,
            None,
            Bool(bool),
            Float(f64),
            Builtin(Builtins),
            ModuleFunction(ModuleFunctions),
            NativeMethod(NativeMethod),
            DefFunction(FunctionId),
            LazyImport(FunctionId),
            Marker(Marker),
            Property(Property),
            $($variant(HeapObjectRead<'h, $payload>),)*
        }

        $(impl<'h> PyValuePayload<'h> for $payload {
            fn from_py_value<'a>(value: &'a mut PyValue<'h>) -> Option<&'a mut HeapObjectRead<'h, Self>> {
                match value {
                    PyValue::$variant(value) => Some(value),
                    _ => None,
                }
            }
        })*

        impl<'h> From<HeapReadOutput<'h>> for PyValue<'h> {
            fn from(value: HeapReadOutput<'h>) -> Self {
                match value {
                    HeapReadOutput::Str(heap_string) => Self::Str(PyStr::Heap(heap_string)),
                    HeapReadOutput::Bytes(value) => Self::Bytes(PyBytes::Heap(value)),
                    HeapReadOutput::LongInt(value) => Self::Int(PyInt::Heap(value)),
                    HeapReadOutput::Object(value) => Self::Object(PyObject::Exact(value)),
                    $(HeapReadOutput::$variant(value) => Self::$variant(value),)*
                }
            }
        }

        impl PyObjectIdentity for PyValue<'_> {
            fn py_identity(&self) -> Identity {
                match self {
                    Self::Str(value) => value.py_identity(),
                    Self::Bytes(value) => value.py_identity(),
                    Self::Int(value) => value.py_identity(),
                    Self::Object(value) => value.py_identity(),
                    Self::Undefined => Identity::Undefined,
                    Self::Ellipsis => Identity::Ellipsis,
                    Self::NotImplemented => Identity::NotImplemented,
                    Self::None => Identity::None,
                    Self::Bool(value) => Identity::Bool(*value),
                    Self::Float(value) => Identity::Float(value.to_bits()),
                    Self::Builtin(value) => Identity::Builtin(*value),
                    Self::NativeMethod(method) => Identity::NativeMethod(*method),
                    Self::ModuleFunction(value) => Identity::ModuleFunction(*value),
                    Self::DefFunction(id) => Identity::DefFunction(id.index()),
                    Self::LazyImport(id) => Identity::LazyImport(id.index()),
                    Self::Marker(value) => Identity::Marker(*value),
                    Self::Property(value) => Identity::Property(*value),
                    $(Self::$variant(value) => value.py_identity(),)*
                }
            }
        }

        impl PyValue<'_> {
            /// Identifies heap reprs needing cycle tracking; scalar views cannot contain cycles.
            fn repr_heap_id(&self) -> Option<HeapId> {
                match self {
                    Self::Str(_) | Self::Bytes(_) | Self::Int(_) | Self::Object(_)
                    | Self::Undefined | Self::Ellipsis | Self::NotImplemented | Self::None
                    | Self::Bool(_) | Self::Float(_) | Self::Builtin(_) | Self::ModuleFunction(_) | Self::NativeMethod(_)
                    | Self::DefFunction(_) | Self::LazyImport(_) | Self::Marker(_) | Self::Property(_) => None,
                    $(Self::$variant(value) => Some(value.id()),)*
                }
            }
        }
    };
    (@collect [$($out:tt)*] $(#[$meta:meta])* Str($storage:ident $payload:ty), $($rest:tt)*) => {
        define_py_value!(@view Str, PyStr::Heap, $payload);
        define_py_value!(@collect [$($out)*] $($rest)*);
    };
    (@collect [$($out:tt)*] $(#[$meta:meta])* Bytes($storage:ident $payload:ty), $($rest:tt)*) => {
        define_py_value!(@view Bytes, PyBytes::Heap, $payload);
        define_py_value!(@collect [$($out)*] $($rest)*);
    };
    (@collect [$($out:tt)*] $(#[$meta:meta])* LongInt($storage:ident $payload:ty), $($rest:tt)*) => {
        define_py_value!(@view Int, PyInt::Heap, $payload);
        define_py_value!(@collect [$($out)*] $($rest)*);
    };
    (@collect [$($out:tt)*] $(#[$meta:meta])* Object($storage:ident $payload:ty), $($rest:tt)*) => {
        define_py_value!(@view Object, PyObject::Exact, $payload);
        define_py_value!(@collect [$($out)*] $($rest)*);
    };
    (@collect [$($out:tt)*] $(#[$meta:meta])* $variant:ident($storage:ident $payload:ty), $($rest:tt)*) => {
        define_py_value!(@collect [$($out)* $variant($payload),] $($rest)*);
    };
    ($($registry:tt)*) => { define_py_value!(@collect [] $($registry)*); };
}
heap_payloads!(define_py_value);

/// Combines concrete dispatch and custom arms in one match, allowing exhaustive protocols.
macro_rules! forward_py_value {
    ($self:expr, |$value:ident| $body:expr, else $fallback:expr) => {
        forward_py_value!($self, |$value| $body, { _ => $fallback, })
    };
    ($self:expr, |$value:ident| $body:expr, {$($custom:tt)*}) => {
        match $self {
            Self::Str($value) => $body,
            Self::Bytes($value) => $body,
            Self::ByteArray($value) => $body,
            Self::List($value) => $body,
            Self::Deque($value) => $body,
            Self::ListIterator($value) => $body,
            Self::DequeIterator($value) => $body,
            Self::TupleIterator($value) => $body,
            Self::StringIterator($value) => $body,
            Self::BytesIterator($value) => $body,
            Self::RangeIterator($value) => $body,
            Self::DictKeyIterator($value) => $body,
            Self::DictItemIterator($value) => $body,
            Self::DictValueIterator($value) => $body,
            Self::SetIterator($value) => $body,
            Self::SequenceIterator($value) => $body,
            Self::CallableIterator($value) => $body,
            Self::MapFilter($value) => $body,
            Self::Generator($value) => $body,
            Self::Itertools($value) => $body,
            Self::DirScan($value) => $body,
            Self::Csv($value) => $body,
            Self::Partial($value) => $body,
            Self::Random($value) => $body,
            Self::HashObject($value) => $body,
            Self::GenericAlias($value) => $body,
            Self::Union($value) => $body,
            Self::ForwardRef($value) => $body,
            Self::TypeAdapter($value) => $body,
            Self::LruCache($value) => $body,
            Self::Tuple($value) => $body,
            Self::NamedTuple($value) => $body,
            Self::NamedTupleClass($value) => $body,
            Self::Dict($value) => $body,
            Self::DictKeysView($value) => $body,
            Self::DictItemsView($value) => $body,
            Self::DictValuesView($value) => $body,
            Self::Set($value) => $body,
            Self::FrozenSet($value) => $body,
            Self::Range($value) => $body,
            Self::Slice($value) => $body,
            Self::HostClass($value) => $body,
            Self::HostClassType($value) => $body,
            Self::Class($value) => $body,
            Self::Instance($value) => $body,
            Self::Object($value) => $body,
            Self::BuiltinDescriptor($value) => $body,
            Self::BoundMethod($value) => $body,
            Self::Super($value) => $body,
            Self::DataclassField($value) => $body,
            Self::DataclassMethod($value) => $body,
            Self::DataclassParams($value) => $body,
            Self::Complex($value) => $body,
            Self::Path($value) => $body,
            Self::OpenFile($value) => $body,
            Self::StringIo($value) => $body,
            Self::BytesIo($value) => $body,
            Self::RePattern($value) => $body,
            Self::ReMatch($value) => $body,
            Self::Date($value) => $body,
            Self::DateTime($value) => $body,
            Self::Time($value) => $body,
            Self::TimeDelta($value) => $body,
            Self::TimeZone($value) => $body,
            Self::Closure($value) => $body,
            Self::Exception($value) => $body,
            Self::FunctionDefaults($value) => $body,
            Self::ExtFunction($value) => $body,
            Self::Decimal($value) => $body,
            Self::DecimalContext($value) => $body,
            Self::DecimalSignalDict($value) => $body,
            Self::DecimalContextManager($value) => $body,
            Self::Int($value) => $body,
            $($custom)*
        }
    };
}

/// Forwards numeric protocols while keeping bool promotion separate from its identity.
macro_rules! numeric_binary {
    ($method:ident, $reflected:literal, |$lhs:ident, $rhs:ident, $vm:ident| $body:expr) => {
        fn $method(&self, other: &Value, $vm: &mut VM<'h>) -> RunResult<Option<Value>> {
            forward_py_value!(self, |value| value.$method(other, $vm), {
                Self::Bool(value) => PyInt::Small(i64::from(*value)).$method(other, $vm),
                Self::Float(value) => float_binary(*value, other, $vm, $reflected, |$lhs, $rhs| $body),
                _ => Ok(None),
            })
        }
    };
    ($method:ident) => {
        fn $method(&self, other: &Value, vm: &mut VM<'h>) -> RunResult<Option<Value>> {
            forward_py_value!(self, |value| value.$method(other, vm), {
                Self::Bool(value) => PyInt::Small(i64::from(*value)).$method(other, vm),
                _ => Ok(None),
            })
        }
    };
}

impl<'h> PyValue<'h> {
    /// Borrows an iterator whose advancement never calls Python or suspends.
    /// Select this path before consuming anything; other sources must use a continuation.
    pub(crate) fn native_iterator(value: &Value, vm: &VM<'h>) -> Option<Self> {
        value.read_heap(vm).map(Self::from).filter(|source| {
            matches!(
                source,
                PyValue::ListIterator(_)
                    | PyValue::DequeIterator(_)
                    | PyValue::TupleIterator(_)
                    | PyValue::StringIterator(_)
                    | PyValue::BytesIterator(_)
                    | PyValue::RangeIterator(_)
                    | PyValue::DictKeyIterator(_)
                    | PyValue::DictItemIterator(_)
                    | PyValue::DictValueIterator(_)
                    | PyValue::SetIterator(_)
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
            Err(error) if error.is_stop_iteration() => {
                error.drop_with(vm);
                Ok(None)
            }
            result => result.map(Some),
        }
    }

    /// Reads a heap object once and opens its normalized Python-type view.
    #[inline]
    pub(crate) fn from_heap(id: HeapId, heap: &HeapReader<'h>) -> Self {
        heap.read(id).into()
    }

    /// Unwraps a Python `Instance` to its native backing view, leaving native values unchanged.
    #[inline]
    pub(crate) fn into_native(self, vm: &VM<'h>) -> Self {
        match self {
            Self::Instance(instance) => instance.native_view(vm),
            native => native,
        }
    }

    /// Converts an integer or an object implementing `__index__` into a repetition count.
    /// Returns `None` for unsupported operands; out-of-range counts raise `OverflowError`.
    /// Negative counts within range become zero.
    pub(crate) fn repeat_count(self, vm: &mut VM<'h>) -> RunResult<Option<usize>> {
        let count = self.py_index_impl_sync(vm)?;
        // An integer may return itself; release its reader before cleaning up the result.
        drop(self);
        let Some(count) = count else {
            return Ok(None);
        };
        defer_drop!(count, vm);

        // Check overflow before clamping: even an oversized negative count must raise.
        let count = count.as_int_with_overflow(vm, || ExcType::overflow_index_sized_int().into())?;
        // In-range negatives mean no repetitions; check that the result fits the host's usize.
        Ok(Some(
            usize::try_from(count.max(0)).map_err(|_| ExcType::overflow_index_sized_int())?,
        ))
    }

    /// Returns the receiver's class for a registered class method.
    pub(crate) fn class_method_receiver(&self, vm: &VM<'h>) -> Option<TypeRef> {
        match self {
            // Struct sequences share the namedtuple view and have no factory class.
            Self::NamedTuple(tuple) => tuple.get(vm.heap).class_id().map(TypeRef::Class),
            _ => Some(self.py_type(vm)),
        }
    }

    /// Handles dynamic namespaces and callable attributes after a native table miss.
    pub(crate) fn call_dynamic_attr(
        &mut self,
        vm: &mut VM<'h>,
        attr: &PyStr<'h>,
        args: ArgValues,
    ) -> RunResult<CallResult> {
        forward_py_value!(self, |value| value.py_call_attr(vm, attr, args), {
            Self::Module(value) => value.py_call_attr(vm, attr, args),
            Self::Builtin(Builtins::Type(ty)) => ty.call_on_class(attr, args, vm),
            Self::DefFunction(func_id) => {
                match annotations::function_call_attr(*func_id, None, &[], attr, args, vm) {
                    Some(result) => result,
                    None => Err(ExcType::attribute_error(self.py_type_name(vm), attr.as_str(vm))),
                }
            }
            _ => {
                args.drop_with(vm);
                Err(ExcType::attribute_error(self.py_type_name(vm), attr.as_str(vm)))
            }
        })
    }

    /// Includes the mutating `defaultdict.__missing__` path outside `PyTrait`.
    pub(crate) fn subscript(self, key: &Value, vm: &mut VM<'h>) -> RunResult<Value> {
        match self {
            Self::Dict(mut dict) if dict.get(vm.heap).is_defaultdict() => match dict.dict_get(key, vm)? {
                Some(value) => Ok(value),
                None => defaultdict_missing(&mut dict, key, vm),
            },
            value => value.py_getitem(key, vm),
        }
    }

    /// The error for assigning an attribute of a type without `py_set_attr`.
    /// The numeric members of `bool` (inherited from `int`) and `float` are read-only.
    fn unsupported_set_attr(&self, name: &PyStr<'h>, vm: &VM<'h>) -> RunError {
        let readonly_owner = match (self, name.static_string(vm)) {
            (Self::Bool(_), member) if is_int_numeric_member(member) => Some("int"),
            (Self::Float(_), Some(StaticStrings::Real | StaticStrings::Imag)) => Some("float"),
            _ => None,
        };
        match readonly_owner {
            Some(owner) => ExcType::attribute_error_not_writable(name.as_str(vm), owner),
            None => ExcType::attribute_error_no_setattr(&self.py_type_name(vm), name.as_str(vm)),
        }
    }

    /// Formats the payload after the caller has handled repr recursion.
    fn repr_inner(&self, f: &mut impl Write, vm: &mut VM<'h>, heap_ids: &mut LazyHeapSet) -> RunResult<()> {
        forward_py_value!(self, |value| value.py_repr_fmt(f, vm, heap_ids), {
            Self::Undefined => Ok(f.write_str("Undefined")?),
            Self::Ellipsis => Ok(f.write_str("Ellipsis")?),
            Self::NotImplemented => Ok(f.write_str("NotImplemented")?),
            Self::None => Ok(f.write_str("None")?),
            Self::Bool(true) => Ok(f.write_str("True")?),
            Self::Bool(false) => Ok(f.write_str("False")?),
            Self::Float(value) => Ok(write!(f, "{}", FormatFloat(*value))?),
            Self::Builtin(value) => Ok(value.py_repr_fmt(f)?),
            Self::NativeMethod(method) if method.is_static() => {
                // CPython shows the defining type's address in `repr(str.maketrans)`
                // even though `__self__` is None. Use Monty's `id(str)` in its place.
                let owner_id = Identity::Builtin(Builtins::Type(method.owner)).encoded();
                Ok(write!(f, "<built-in method {} of type object at 0x{owner_id:x}>", vm.interns.get_str(method.name))?)
            }
            Self::NativeMethod(method) => Ok(write!(f, "<method '{}' of '{}' objects>", vm.interns.get_str(method.name), method.owner.name())?),
            Self::ModuleFunction(function) => {
                let py_id = self.py_identity().into_value(vm.heap);
                defer_drop!(py_id, vm);
                Ok(function.py_repr_fmt(f, PythonIdDisplay::new(py_id, vm.heap))?)
            }
            Self::DefFunction(id) => {
                let py_id = self.py_identity().into_value(vm.heap);
                defer_drop!(py_id, vm);
                Ok(vm.interns
                    .get_function(*id)
                    .py_repr_fmt(f, vm.interns, PythonIdDisplay::new(py_id, vm.heap))?)
            }
            Self::LazyImport(_) => Ok(f.write_str("<lazy import>")?),
            Self::Marker(value) => Ok(value.py_repr_fmt(f)?),
            Self::Property(value) => Ok(write!(f, "<property {value:?}>")?),
            Self::Cell(cell) => Ok(write!(f, "<cell: {} object>", cell.get(vm.heap).0.py_type_name(vm))?),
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
}

impl<'h> PyTrait<'h> for PyValue<'h> {
    fn py_matmul_impl(&self, other: &Value, vm: &mut VM<'h>) -> RunResult<Option<Value>> {
        forward_py_value!(self, |value| value.py_matmul_impl(other, vm), else Ok(None))
    }

    fn py_rmatmul_impl(&self, other: &Value, vm: &mut VM<'h>) -> RunResult<Option<Value>> {
        forward_py_value!(self, |value| value.py_rmatmul_impl(other, vm), else Ok(None))
    }

    fn py_call(&mut self, args: ArgValues, vm: &mut VM<'h>) -> RunResult<CallResult> {
        forward_py_value!(
            self,
            |value| value.py_call(args, vm),
            else {
                args.drop_with(vm);
                Err(ExcType::type_error_not_callable_object(&self.py_type_name(vm)))
            }
        )
    }

    fn py_is_iterator(&self, vm: &VM<'h>) -> bool {
        match self {
            // A user-defined class is an iterator only if it defines `__next__`.
            Self::Instance(inst) => inst.py_is_iterator(vm),
            // Every built-in iterator is identified by its type, so there is no
            // list to keep in step with new iterator types here.
            other => other.py_type(vm).is_iterator(),
        }
    }

    fn py_is_iterable(&self, vm: &VM<'h>) -> bool {
        forward_py_value!(self, |value| value.py_is_iterable(vm), else false)
    }

    fn py_is_context_manager(&self, vm: &VM<'h>) -> bool {
        // A real __enter__ may raise AttributeError; check protocol support before calling it.
        forward_py_value!(self, |value| value.py_is_context_manager(vm), else false)
    }

    fn py_enter(&mut self, vm: &mut VM<'h>) -> RunResult<CallResult> {
        forward_py_value!(
            self,
            |value| value.py_enter(vm),
            else { Err(ExcType::attribute_error(self.py_type_name(vm), "__enter__")) }
        )
    }

    fn py_exit(&mut self, vm: &mut VM<'h>, exc: Option<HeapId>) -> RunResult<CallResult> {
        forward_py_value!(
            self,
            |value| value.py_exit(vm, exc),
            else { Err(ExcType::attribute_error(self.py_type_name(vm), "__exit__")) }
        )
    }

    fn py_iadd_impl(&mut self, other: &Value, vm: &mut VM<'h>) -> RunResult<bool> {
        forward_py_value!(self, |value| value.py_iadd_impl(other, vm), else Ok(false))
    }

    fn py_imul_impl(&mut self, other: &Value, vm: &mut VM<'h>) -> RunResult<bool> {
        forward_py_value!(self, |value| value.py_imul_impl(other, vm), else Ok(false))
    }

    fn py_ixor_impl(&mut self, other: &Value, vm: &mut VM<'h>) -> RunResult<bool> {
        forward_py_value!(self, |value| value.py_ixor_impl(other, vm), else Ok(false))
    }

    fn py_isub_impl(&mut self, other: &Value, vm: &mut VM<'h>) -> RunResult<bool> {
        forward_py_value!(self, |value| value.py_isub_impl(other, vm), else Ok(false))
    }

    fn py_iand_impl(&mut self, other: &Value, vm: &mut VM<'h>) -> RunResult<bool> {
        forward_py_value!(self, |value| value.py_iand_impl(other, vm), else Ok(false))
    }

    fn py_ior_impl(&mut self, other: &Value, vm: &mut VM<'h>) -> RunResult<bool> {
        forward_py_value!(self, |value| value.py_ior_impl(other, vm), else Ok(false))
    }

    fn py_richcompare_impl(&self, other: &Value, op: RichCompareOp, vm: &mut VM<'h>) -> RunResult<Value> {
        forward_py_value!(self, |value| value.py_richcompare_impl(other, op, vm), {
            Self::Bool(value) => Ok(Number::Int(i64::from(*value)).richcompare(other, op, vm)),
            Self::Float(value) => Ok(Number::Float(*value).richcompare(other, op, vm)),
            _ if op.is_equality() => Ok(op.equality_result(self.py_eq_impl(other, vm)?)),
            _ => Ok(Value::NotImplemented),
        })
    }

    fn py_setitem(&mut self, key: Value, value: Value, vm: &mut VM<'h>) -> RunResult<()> {
        forward_py_value!(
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

    fn py_delitem(&self, key: Value, vm: &mut VM<'h>) -> RunResult<()> {
        forward_py_value!(
            self,
            |item| item.py_delitem(key, vm),
            else {
                key.drop_with(vm);
                Err(self.unsupported_delitem(vm))
            }
        )
    }

    fn py_set_attr(&mut self, name: &PyStr<'h>, value: Value, vm: &mut VM<'h>) -> RunResult<()> {
        if let Self::Module(module) = self {
            return module.py_set_attr(name, value, vm);
        }
        forward_py_value!(
            self,
            |item| item.py_set_attr(name, value, vm),
            else {
                value.drop_with(vm);
                Err(self.unsupported_set_attr(name, vm))
            }
        )
    }

    fn py_getattr(&self, attr: &PyStr<'h>, vm: &mut VM<'h>) -> RunResult<Option<CallResult>> {
        forward_py_value!(
            self,
            |value| value.py_getattr(attr, vm),
            else {
                match self {
                    Self::Module(m) => m.py_getattr(attr, vm),
                    Self::Exception(e) => e.py_getattr(attr, vm),
                    // `bool` inherits `int`'s numeric members.
                    Self::Bool(value) => PyInt::Small(i64::from(*value)).py_getattr(attr, vm),
                    Self::Float(value) => Ok(match attr.static_string(vm) {
                        Some(StaticStrings::Real) => Some(CallResult::Value(Value::Float(*value))),
                        Some(StaticStrings::Imag) => Some(CallResult::Value(Value::Float(0.0))),
                        _ => None,
                    }),
                    _ => Ok(None),
                }
            }
        )
    }

    fn py_hash(&self, vm: &mut VM<'h>) -> RunResult<Option<HashValue>> {
        forward_py_value!(self, |value| value.py_hash(vm), {
            Self::Cell(value) => Ok(Some(identity_hash(value.id()))),
            Self::Module(value) => Ok(Some(identity_hash(value.id()))),
            Self::Task(value) => Ok(Some(identity_hash(value.id()))),
            Self::GatherFuture(value) => Ok(Some(identity_hash(value.id()))),
            Self::ExternalFuture(value) => Ok(Some(identity_hash(value.id()))),
            Self::Undefined => Value::Undefined.py_hash(vm),
            Self::Ellipsis => Value::Ellipsis.py_hash(vm),
            Self::NotImplemented => Value::NotImplemented.py_hash(vm),
            Self::None => Value::None.py_hash(vm),
            Self::Bool(value) => Value::Bool(*value).py_hash(vm),
            Self::Float(value) => Value::Float(*value).py_hash(vm),
            Self::Builtin(value) => Value::Builtin(*value).py_hash(vm),
            Self::NativeMethod(method) => Value::NativeMethod(*method).py_hash(vm),
            Self::ModuleFunction(value) => Value::ModuleFunction(*value).py_hash(vm),
            Self::DefFunction(id) => Value::DefFunction(*id).py_hash(vm),
            Self::LazyImport(id) => Value::LazyImport(*id).py_hash(vm),
            Self::Marker(value) => Value::Marker(*value).py_hash(vm),
            Self::Property(value) => Value::Property(*value).py_hash(vm),
            _ => Ok(None),
        })
    }

    fn py_iter(&self, vm: &mut VM<'h>) -> RunResult<CallResult> {
        forward_py_value!(self, |value| value.py_iter(vm),
            else Err(ExcType::type_error_not_iterable(&self.py_type_name(vm))))
    }

    fn py_next(&mut self, vm: &mut VM<'h>) -> RunResult<Option<CallResult>> {
        forward_py_value!(self, |value| value.py_next(vm),
            else Err(ExcType::type_error_not_iterator(&self.py_type_name(vm))))
    }

    fn py_length_hint(&self, vm: &VM<'h>) -> usize {
        forward_py_value!(self, |value| value.py_length_hint(vm), else 0)
    }

    fn py_type(&self, vm: &VM<'h>) -> TypeRef {
        forward_py_value!(self, |value| value.py_type(vm), {
            Self::Undefined => panic!("Cannot get type of undefined value"),
            Self::Ellipsis => Type::Ellipsis.into(),
            Self::NotImplemented => Type::NotImplementedType.into(),
            Self::None => Type::NoneType.into(),
            Self::Bool(_) => Type::Bool.into(),
            Self::Float(_) => Type::Float.into(),
            Self::Builtin(value) => value.py_type().into(),
            Self::NativeMethod(method) => method.kind().into(),
            Self::ModuleFunction(_) => Type::BuiltinFunction.into(),
            Self::DefFunction(_) => Type::Function.into(),
            Self::LazyImport(_) => Type::Object.into(),
            Self::Marker(value) => value.py_type().into(),
            Self::Property(_) => Type::Property.into(),
            Self::Cell(_) => Type::Cell.into(),
            Self::Module(_) => Type::Module.into(),
            Self::Coroutine(_) | Self::GatherFuture(_) | Self::ExternalFuture(_) => Type::Coroutine.into(),
            Self::Task(_) => Type::Task.into(),
            Self::WaitFuture(_) => Type::Coroutine.into(),
        })
    }

    fn py_type_name(&self, vm: &VM<'h>) -> Cow<'h, str> {
        forward_py_value!(self, |value| value.py_type_name(vm), else self.py_type(vm).name(vm.heap, vm.interns))
    }

    fn py_len_impl(&self, vm: &mut VM<'h>) -> RunResult<Option<CallResult>> {
        forward_py_value!(self, |value| value.py_len_impl(vm), else Ok(None))
    }

    fn py_bool(&self, vm: &mut VM<'h>) -> RunResult<CallResult> {
        forward_py_value!(self, |value| value.py_bool(vm), {
            Self::NotImplemented => Err(SimpleException::new_msg(
                ExcType::TypeError, "NotImplemented should not be used in a boolean context",
            ).into()),
            Self::Undefined | Self::None => Ok(CallResult::Value(Value::Bool(false))),
            Self::Bool(value) => Ok(CallResult::Value(Value::Bool(*value))),
            Self::Float(value) => Ok(CallResult::Value(Value::Bool(*value != 0.0))),
            _ => Ok(CallResult::Value(Value::Bool(true))),
        })
    }

    fn py_repr_fmt(&self, f: &mut impl Write, vm: &mut VM<'h>, heap_ids: &mut LazyHeapSet) -> RunResult<()> {
        if let Some(id) = self.repr_heap_id() {
            if heap_ids.contains(&id) {
                Ok(f.write_str(match self {
                    Self::List(_) | Self::Deque(_) => "[...]",
                    Self::Tuple(_) => "(...)",
                    Self::Dict(_) => "{...}",
                    _ => "...",
                })?)
            } else if matches!(self, Self::Instance(_) | Self::Exception(_)) {
                // Dataclass/Exception reprs recurse until the VM's guard raises RecursionError,
                // while container cycles (e.g. list containing exc) are caught by heap_ids.
                self.repr_inner(f, vm, heap_ids)
            } else {
                heap_ids.insert(id);
                let result = self.repr_inner(f, vm, heap_ids);
                heap_ids.remove(&id);
                result
            }
        } else {
            self.repr_inner(f, vm, heap_ids)
        }
    }

    fn py_str(&self, vm: &mut VM<'h>) -> RunResult<Value> {
        forward_py_value!(self, |value| value.py_str(vm), else self.py_repr(vm))
    }

    fn py_contains_impl(&self, item: &Value, vm: &mut VM<'h>) -> RunResult<Option<bool>> {
        forward_py_value!(self, |value| value.py_contains_impl(item, vm), else Ok(None))
    }

    fn py_eq_impl(&self, other: &Value, vm: &mut VM<'h>) -> RunResult<Option<bool>> {
        forward_py_value!(self, |value| value.py_eq_impl(other, vm), {
            Self::Undefined => Value::Undefined.py_eq_impl(other, vm),
            Self::Ellipsis => Value::Ellipsis.py_eq_impl(other, vm),
            Self::NotImplemented => Value::NotImplemented.py_eq_impl(other, vm),
            Self::None => Value::None.py_eq_impl(other, vm),
            Self::Bool(value) => Value::Bool(*value).py_eq_impl(other, vm),
            Self::Float(value) => Value::Float(*value).py_eq_impl(other, vm),
            Self::Builtin(value) => Value::Builtin(*value).py_eq_impl(other, vm),
            Self::NativeMethod(method) => Value::NativeMethod(*method).py_eq_impl(other, vm),
            Self::ModuleFunction(value) => Value::ModuleFunction(*value).py_eq_impl(other, vm),
            Self::DefFunction(id) => Value::DefFunction(*id).py_eq_impl(other, vm),
            Self::LazyImport(id) => Value::LazyImport(*id).py_eq_impl(other, vm),
            Self::Marker(value) => Value::Marker(*value).py_eq_impl(other, vm),
            Self::Property(value) => Value::Property(*value).py_eq_impl(other, vm),
            _ => Ok(None),
        })
    }

    fn py_add_impl(&self, other: &Value, vm: &mut VM<'h>) -> RunResult<Option<Value>> {
        forward_py_value!(self, |value| value.py_add_impl(other, vm), {
            Self::Bool(value) => PyInt::Small(i64::from(*value)).py_add_impl(other, vm),
            Self::Float(lhs) => Ok(match other {
                Value::Int(rhs) => Some(Value::Float(lhs + *rhs as f64)),
                Value::Bool(rhs) => Some(Value::Float(lhs + f64::from(*rhs))),
                Value::Float(rhs) => Some(Value::Float(lhs + rhs)),
                _ => None,
            }),
            _ => Ok(None),
        })
    }

    fn py_mul_impl(&self, other: &Value, vm: &mut VM<'h>) -> RunResult<Option<Value>> {
        forward_py_value!(self, |value| value.py_mul_impl(other, vm), {
            Self::Bool(value) => PyInt::Small(i64::from(*value)).py_mul_impl(other, vm),
            Self::Float(lhs) => Ok(match other {
                Value::Int(rhs) => Some(Value::Float(lhs * *rhs as f64)),
                Value::Bool(rhs) => Some(Value::Float(lhs * f64::from(*rhs))),
                Value::Float(rhs) => Some(Value::Float(lhs * rhs)),
                _ => None,
            }),
            _ => Ok(None),
        })
    }

    fn py_radd_impl(&self, other: &Value, vm: &mut VM<'h>) -> RunResult<Option<Value>> {
        forward_py_value!(self, |value| value.py_radd_impl(other, vm), else Ok(None))
    }

    fn py_rmul_impl(&self, other: &Value, vm: &mut VM<'h>) -> RunResult<Option<Value>> {
        forward_py_value!(self, |value| value.py_rmul_impl(other, vm), else Ok(None))
    }

    numeric_binary!(py_sub_impl, false, |lhs, rhs, vm| Ok(Value::Float(lhs - rhs)));
    numeric_binary!(py_rsub_impl, true, |lhs, rhs, vm| Ok(Value::Float(lhs - rhs)));
    numeric_binary!(py_truediv_impl, false, |lhs, rhs, vm| {
        if rhs == 0.0 {
            Err(ExcType::zero_division().into())
        } else {
            Ok(Value::Float(lhs / rhs))
        }
    });
    numeric_binary!(py_rtruediv_impl, true, |lhs, rhs, vm| {
        if rhs == 0.0 {
            Err(ExcType::zero_division().into())
        } else {
            Ok(Value::Float(lhs / rhs))
        }
    });
    numeric_binary!(py_floordiv_impl, false, |lhs, rhs, vm| {
        if rhs == 0.0 {
            Err(ExcType::zero_division().into())
        } else {
            Ok(Value::Float(py_float_divmod(lhs, rhs).0))
        }
    });
    numeric_binary!(py_rfloordiv_impl, true, |lhs, rhs, vm| {
        if rhs == 0.0 {
            Err(ExcType::zero_division().into())
        } else {
            Ok(Value::Float(py_float_divmod(lhs, rhs).0))
        }
    });
    numeric_binary!(py_mod_impl, false, |lhs, rhs, vm| {
        if rhs == 0.0 {
            Err(ExcType::zero_division().into())
        } else {
            Ok(Value::Float(py_float_mod(lhs, rhs)))
        }
    });
    numeric_binary!(py_rmod_impl, true, |lhs, rhs, vm| {
        if rhs == 0.0 {
            Err(ExcType::zero_division().into())
        } else {
            Ok(Value::Float(py_float_mod(lhs, rhs)))
        }
    });
    numeric_binary!(py_divmod_impl, false, |lhs, rhs, vm| float_divmod_tuple(
        lhs, rhs, vm.heap
    ));
    numeric_binary!(py_rdivmod_impl, true, |lhs, rhs, vm| float_divmod_tuple(
        lhs, rhs, vm.heap
    ));
    numeric_binary!(py_rand_impl);
    numeric_binary!(py_rxor_impl);
    numeric_binary!(py_lshift_impl);
    numeric_binary!(py_rlshift_impl);
    numeric_binary!(py_rshift_impl);
    numeric_binary!(py_rrshift_impl);

    fn py_index_impl(&self, vm: &mut VM<'h>) -> RunResult<Option<CallResult>> {
        forward_py_value!(self, |value| value.py_index_impl(vm), {
            Self::Bool(value) => Ok(Some(CallResult::Value(Value::Int(i64::from(*value))))),
            _ => Ok(None),
        })
    }

    fn py_neg_impl(&self, vm: &mut VM<'h>) -> RunResult<Option<Value>> {
        forward_py_value!(self, |value| value.py_neg_impl(vm), {
            Self::Bool(value) => PyInt::Small(i64::from(*value)).py_neg_impl(vm),
            Self::Float(value) => Ok(Some(Value::Float(-value))),
            _ => Ok(None),
        })
    }

    fn py_abs_impl(&self, vm: &mut VM<'h>) -> RunResult<Option<Value>> {
        forward_py_value!(self, |value| value.py_abs_impl(vm), {
            Self::Bool(value) => Ok(Some(Value::Int(i64::from(*value)))),
            Self::Float(value) => Ok(Some(Value::Float(value.abs()))),
            _ => Ok(None),
        })
    }

    fn py_invert_impl(&self, vm: &mut VM<'h>) -> RunResult<Option<Value>> {
        forward_py_value!(self, |value| value.py_invert_impl(vm), {
            Self::Bool(value) => Ok(Some(Value::Int(!i64::from(*value)))),
            _ => Ok(None),
        })
    }

    fn py_round_impl(&self, ndigits: Option<&Value>, vm: &mut VM<'h>) -> RunResult<Option<Value>> {
        forward_py_value!(self, |value| value.py_round_impl(ndigits, vm), {
            Self::Bool(value) => PyInt::Small(i64::from(*value)).py_round_impl(ndigits, vm),
            Self::Float(value) => {
                let digits = round_digits(ndigits, vm)?;
                round_float(*value, digits, vm.heap).map(Some)
            }
            _ => Ok(None),
        })
    }

    fn py_int_impl(&self, vm: &mut VM<'h>) -> RunResult<Option<Value>> {
        forward_py_value!(self, |value| value.py_int_impl(vm), {
            Self::Bool(value) => Ok(Some(Value::Int(i64::from(*value)))),
            Self::Float(value) => LongInt::value_from_f64(*value, vm.heap).map(Some),
            _ => Ok(None),
        })
    }

    fn py_float_impl(&self, vm: &mut VM<'h>) -> RunResult<Option<f64>> {
        forward_py_value!(self, |value| value.py_float_impl(vm), {
            Self::Bool(value) => Ok(Some(f64::from(*value))),
            Self::Float(value) => Ok(Some(*value)),
            _ => Ok(None),
        })
    }

    fn py_floor_impl(&self, vm: &mut VM<'h>) -> RunResult<Option<Value>> {
        forward_py_value!(self, |value| value.py_floor_impl(vm), {
            Self::Bool(value) => Ok(Some(Value::Int(i64::from(*value)))),
            Self::Float(value) => LongInt::value_from_f64(value.floor(), vm.heap).map(Some),
            _ => Ok(None),
        })
    }

    fn py_ceil_impl(&self, vm: &mut VM<'h>) -> RunResult<Option<Value>> {
        forward_py_value!(self, |value| value.py_ceil_impl(vm), {
            Self::Bool(value) => Ok(Some(Value::Int(i64::from(*value)))),
            Self::Float(value) => LongInt::value_from_f64(value.ceil(), vm.heap).map(Some),
            _ => Ok(None),
        })
    }

    fn py_trunc_impl(&self, vm: &mut VM<'h>) -> RunResult<Option<Value>> {
        forward_py_value!(self, |value| value.py_trunc_impl(vm), {
            Self::Bool(value) => Ok(Some(Value::Int(i64::from(*value)))),
            Self::Float(value) => LongInt::value_from_f64(*value, vm.heap).map(Some),
            _ => Ok(None),
        })
    }

    fn py_pos_impl(&self, vm: &mut VM<'h>) -> RunResult<Option<Value>> {
        forward_py_value!(self, |value| value.py_pos_impl(vm), {
            Self::Bool(value) => Ok(Some(Value::Int(i64::from(*value)))),
            Self::Float(value) => Ok(Some(Value::Float(*value))),
            _ => Ok(None),
        })
    }

    fn py_pow_impl(&self, other: &Value, modulus: Option<&Value>, vm: &mut VM<'h>) -> RunResult<Option<Value>> {
        forward_py_value!(self, |value| value.py_pow_impl(other, modulus, vm), {
            Self::Bool(value) => PyInt::Small(i64::from(*value)).py_pow_impl(other, modulus, vm),
            Self::Float(_) if modulus.is_some() => Err(ExcType::type_error_pow_modulo()),
            Self::Float(value) => float_binary(*value, other, vm, false, |base, exp| float_pow_value(base, exp, vm.heap)),
            _ => Ok(None),
        })
    }

    fn py_rpow_impl(&self, other: &Value, modulus: Option<&Value>, vm: &mut VM<'h>) -> RunResult<Option<Value>> {
        forward_py_value!(self, |value| value.py_rpow_impl(other, modulus, vm), {
            Self::Float(_) if modulus.is_some() => Err(ExcType::type_error_pow_modulo()),
            _ => Ok(None),
        })
    }

    fn py_and_impl(&self, other: &Value, vm: &mut VM<'h>) -> RunResult<Option<Value>> {
        forward_py_value!(self, |value| value.py_and_impl(other, vm), {
            Self::Bool(lhs) if let Value::Bool(rhs) = other => Ok(Some(Value::Bool(*lhs && *rhs))),
            Self::Bool(value) => PyInt::Small(i64::from(*value)).py_and_impl(other, vm),
            _ => Ok(None),
        })
    }

    fn py_or_impl(&self, other: &Value, vm: &mut VM<'h>) -> RunResult<Option<Value>> {
        forward_py_value!(self, |value| value.py_or_impl(other, vm), {
            Self::Bool(lhs) if let Value::Bool(rhs) = other => Ok(Some(Value::Bool(*lhs || *rhs))),
            Self::Bool(value) => PyInt::Small(i64::from(*value)).py_or_impl(other, vm),
            Self::Builtin(value) => Union::try_or(&Value::Builtin(*value), other, vm),
            Self::None => Union::try_or(&Value::None, other, vm),
            Self::Marker(value) => Union::try_or(&Value::Marker(*value), other, vm),
            _ => Ok(None),
        })
    }

    fn py_ror_impl(&self, other: &Value, vm: &mut VM<'h>) -> RunResult<Option<Value>> {
        forward_py_value!(self, |value| value.py_ror_impl(other, vm), {
            Self::Builtin(value) => Union::try_or(other, &Value::Builtin(*value), vm),
            Self::None => Union::try_or(other, &Value::None, vm),
            Self::Marker(value) => Union::try_or(other, &Value::Marker(*value), vm),
            _ => Ok(None),
        })
    }

    fn py_xor_impl(&self, other: &Value, vm: &mut VM<'h>) -> RunResult<Option<Value>> {
        forward_py_value!(self, |value| value.py_xor_impl(other, vm), {
            Self::Bool(lhs) if let Value::Bool(rhs) = other => Ok(Some(Value::Bool(*lhs ^ *rhs))),
            Self::Bool(value) => PyInt::Small(i64::from(*value)).py_xor_impl(other, vm),
            _ => Ok(None),
        })
    }

    fn py_call_attr(&mut self, vm: &mut VM<'h>, attr: &PyStr<'h>, args: ArgValues) -> RunResult<CallResult> {
        let ty = match self {
            // Class objects resolve members in their own namespace before metaclass methods.
            Self::Class(_) | Self::HostClassType(_) | Self::Builtin(Builtins::Type(_)) => None,
            // These markers report TextIOWrapper for type(), but carry no file methods.
            Self::Marker(Marker(StaticStrings::Stdout | StaticStrings::Stderr)) => None,
            // Namedtuple instances report their class in TypeRef but share native tuple storage.
            Self::NamedTuple(_) => Some(Type::NamedTuple),
            _ => self.py_type(vm).native(),
        };
        if let Some(ty) = ty {
            ty.call_attr(self, attr, args, vm)
        } else {
            self.call_dynamic_attr(vm, attr, args)
        }
    }

    fn py_getitem(&self, key: &Value, vm: &mut VM<'h>) -> RunResult<Value> {
        forward_py_value!(self, |value| value.py_getitem(key, vm), {
            Self::Builtin(Builtins::Type(t)) if t.has_class_getitem() => Ok(GenericAlias::subscript(*t, key.clone_with_heap(vm), vm)),
            Self::Builtin(Builtins::Type(Type::Union)) => Union::subscript(key.clone_with_heap(vm), vm),
            Self::Marker(Marker(StaticStrings::Optional)) => Union::optional(key.clone_with_heap(vm), vm),
            Self::Marker(form) if form.is_generic_form() => GenericAlias::subscript_special(*form, key.clone_with_heap(vm), vm),
            // CPython's wording per kind of `typing` object: `Any` and `TypeVar`
            // are classes, `Self` and friends special forms, the two bases generic.
            Self::Marker(Marker(StaticStrings::Any)) => Err(ExcType::type_error_type_not_subscriptable("Any")),
            Self::Marker(Marker(StaticStrings::TypeVar)) => Err(ExcType::type_error_type_not_subscriptable("typing.TypeVar")),
            Self::Marker(Marker(form @ (StaticStrings::Generic | StaticStrings::Protocol))) => Err(ExcType::type_error(format!(
                "Parameters to {}[...] must all be type variables or parameter specification variables.",
                <&str>::from(*form)
            ))),
            Self::Marker(form) if form.py_type() == Type::SpecialForm => {
                Err(ExcType::type_error(format!("typing.{} is not subscriptable", <&str>::from(form.0))))
            }
            Self::Builtin(Builtins::Type(t)) => Err(ExcType::type_error_type_not_subscriptable(t.name())),
            _ => Err(ExcType::type_error_not_sub(&self.py_type_name(vm))),
        })
    }
}

/// Borrowed integer payload used to format a Python `id()` in callable reprs.
enum PythonIdDisplay<'a> {
    Int(i64),
    LongInt(&'a BigInt),
}

impl<'a> PythonIdDisplay<'a> {
    /// Extracts the integer payload returned by the structural identity encoder.
    fn new(value: &'a Value, heap: &'a Heap) -> Self {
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

#[cfg(test)]
mod tests {
    use monty_types::{CompileOptions, ResourceTracker};

    use super::*;
    use crate::{
        builtins::BuiltinsFunctions,
        defer_drop_mut,
        exception_private::PyException,
        heap::{DropGuard, HeapData, TrackedHeap},
        heap_data::CellValue,
        intern::{BytesId, CompileInterns, LongIntId, StringId},
        modules::math::MathFunctions,
        run::Executor,
        types::{
            Bytes, List,
            long_int::call_subtype_descriptor,
            property::ZeroArgOsProperty,
            str::{InlineStr, allocate_string_on_heap},
        },
    };

    struct TestIds {
        string: StringId,
        bytes: BytesId,
        integer: LongIntId,
        function: FunctionId,
    }

    fn with_vm(test: impl for<'h> FnOnce(&mut VM<'h>, TestIds)) {
        let mut executor = Executor::new(
            "def example():\n    return 1".to_owned(),
            "test.py",
            Vec::new(),
            CompileOptions::default(),
        )
        .unwrap();
        let ids = {
            let mut interns = CompileInterns::direct(&mut executor.tables.interns);
            TestIds {
                string: interns.intern("aé🐍b"),
                bytes: interns.intern_bytes(b"a\0\xff"),
                integer: interns.intern_long_int(BigInt::from(1_u128 << 100)),
                function: FunctionId::from_index(0),
            }
        };
        let mut heap = TrackedHeap::new(16, ResourceTracker::default());
        executor.program.with_test_vm(&mut heap, &mut executor.tables, |vm| {
            test(vm, ids);
        });
    }

    #[test]
    fn normalized_hashes_match_value_hashes_across_representations() {
        with_vm(|vm, ids| {
            let values = vec![
                Value::Undefined,
                Value::Ellipsis,
                Value::NotImplemented,
                Value::None,
                Value::Bool(true),
                Value::Float(1.25),
                Value::from(BuiltinsFunctions::Len),
                Value::from(Type::ValueError),
                Value::from(Type::List),
                Value::from(Type::Type),
                Value::ModuleFunction(ModuleFunctions::Math(MathFunctions::Sqrt)),
                Value::DefFunction(ids.function),
                Value::Marker(Marker(StaticStrings::Optional)),
                Value::Property(Property::Os(ZeroArgOsProperty::GetEnviron)),
                Value::Int(42),
                Value::InternLongInt(ids.integer),
                LongInt::new(BigInt::from(1_u128 << 100)).into_value(vm.heap),
                Value::InternString(ids.string),
                Value::InlineString(InlineStr::new("aé🐍b").unwrap()),
                allocate_string_on_heap("aé🐍b", vm.heap),
                Value::InternBytes(ids.bytes),
                Bytes::allocate(b"a\0\xff".to_vec(), vm.heap),
            ];
            defer_drop!(values, vm);
            for value in values {
                let expected = value.py_hash(vm).unwrap();
                assert_eq!(value.py_value(vm).py_hash(vm).unwrap(), expected);
            }
        });
    }

    #[test]
    fn identity_and_unsupported_hash_protocols_survive_conversion() {
        with_vm(|vm, _| {
            let cell_id = vm.heap.allocate(HeapData::Cell(CellValue(Value::None)));
            let cell = Value::Ref(cell_id);
            defer_drop!(cell, vm);
            assert_eq!(cell.py_value(vm).py_hash(vm).unwrap(), Some(identity_hash(cell_id)));

            let exception_id = vm.heap.allocate(HeapData::Exception(Box::new(PyException::new(
                ExcType::ValueError,
                None,
            ))));
            let exception = Value::Ref(exception_id);
            defer_drop!(exception, vm);
            assert_eq!(
                exception.py_value(vm).py_hash(vm).unwrap(),
                Some(identity_hash(exception_id))
            );

            let list = Value::allocate(List::new(Vec::new()), vm.heap);
            defer_drop!(list, vm);
            assert_eq!(list.py_value(vm).py_hash(vm).unwrap(), None);
        });
    }

    #[test]
    fn native_method_descriptor_preserves_its_value_semantics() {
        with_vm(|vm, _| {
            let name = PyStr::Interned(vm.interns.intern_static(StaticStrings::Append));
            let descriptor = Type::List.class_getattr(&name, vm).unwrap();
            defer_drop!(descriptor, vm);
            let view = descriptor.py_value(vm);
            assert_eq!(view.py_type(vm), Type::MethodDescriptor);
            assert_eq!(descriptor.py_type_heap(vm.heap), Type::MethodDescriptor);
            assert!(view.py_identity() == descriptor.id());
            assert_eq!(view.py_hash(vm).unwrap(), descriptor.py_hash(vm).unwrap());
            assert_eq!(view.py_eq_impl(descriptor, vm).unwrap(), Some(true));
            assert_eq!(view.py_eq_impl(&Value::None, vm).unwrap(), None);
        });
    }

    #[test]
    fn int_subtype_adapter_preserves_an_integer_receiver() {
        with_vm(|vm, _| {
            let name = PyStr::Interned(vm.interns.intern_static(StaticStrings::BitLength));
            let mut receiver = PyValue::Int(PyInt::Small(8));
            call_subtype_descriptor(
                &mut receiver,
                &name,
                |receiver, _, _| {
                    assert!(matches!(receiver, PyValue::Int(PyInt::Small(8))));
                    Ok(CallResult::Value(Value::None))
                },
                ArgValues::Empty,
                vm,
            )
            .unwrap();
        });
    }

    #[test]
    fn normalized_iterators_retain_their_source_and_preserve_items() {
        with_vm(|vm, ids| {
            let values = vec![
                Value::InternString(ids.string),
                Value::InlineString(InlineStr::new("aé🐍b").unwrap()),
                allocate_string_on_heap("aé🐍b", vm.heap),
                Value::InternBytes(ids.bytes),
                Bytes::allocate(b"a\0\xff".to_vec(), vm.heap),
            ];
            defer_drop_mut!(values, vm);
            while let Some(value) = values.pop() {
                let mut owner = DropGuard::new(value, vm);
                let (value, vm) = owner.as_parts_mut();
                let view = value.py_value(vm);
                assert!(view.py_is_iterable(vm));
                assert!(!view.py_is_iterator(vm));
                let (expected, iterator_type, bytes): (Vec<String>, _, _) = match &view {
                    PyValue::Str(string) => (
                        string.as_str(vm).chars().map(|c| c.to_string()).collect(),
                        Type::StrIterator,
                        false,
                    ),
                    PyValue::Bytes(bytes) => (
                        bytes.as_slice(vm).iter().map(u8::to_string).collect(),
                        Type::BytesIterator,
                        true,
                    ),
                    _ => unreachable!(),
                };
                let iterator = view.py_iter(vm).unwrap().require_synchronous(vm).unwrap();
                drop(view);
                let (value, vm) = owner.into_parts();
                value.drop_with(vm);
                defer_drop_mut!(iterator, vm);
                assert_eq!(iterator.py_type(vm), iterator_type);
                assert!(iterator.py_is_iterator(vm));
                let mut actual = Vec::new();
                while let Some(item) = iterator.read(vm).py_next(vm).unwrap() {
                    defer_drop!(item, vm);
                    actual.push(if bytes {
                        let Value::Int(byte) = item else {
                            panic!("bytes must yield integers")
                        };
                        byte.to_string()
                    } else {
                        item.as_str(vm).unwrap().to_owned()
                    });
                }
                assert_eq!(actual, expected);
            }
        });
    }

    #[test]
    fn unsupported_protocols_report_errors_and_release_owned_arguments() {
        with_vm(|vm, _| {
            let payload_id = vm.heap.allocate(HeapData::List(List::new(Vec::new())));
            {
                let payload = Value::Ref(payload_id);
                defer_drop!(payload, vm);
                let subjects = vec![Value::None, Value::InlineString(InlineStr::new("text").unwrap())];
                defer_drop!(subjects, vm);
                let name = PyStr::Inline(InlineStr::new("missing").unwrap());
                for subject in subjects {
                    let mut view = subject.py_value(vm);
                    assert!(!view.py_is_context_manager(vm));
                    assert!(view.py_enter(vm).err().unwrap().is_catchable(ExcType::AttributeError));
                    assert!(
                        view.py_exit(vm, None)
                            .err()
                            .unwrap()
                            .is_catchable(ExcType::AttributeError)
                    );
                    assert!(view.py_next(vm).err().unwrap().is_catchable(ExcType::TypeError));
                    if matches!(subject, Value::None) {
                        assert!(view.py_iter(vm).err().unwrap().is_catchable(ExcType::TypeError));
                    }
                    assert!(view.py_getattr(&name, vm).unwrap().is_none());
                    assert!(
                        view.py_call(ArgValues::One(payload.clone_with_heap(vm)), vm)
                            .err()
                            .unwrap()
                            .is_catchable(ExcType::TypeError)
                    );
                    assert!(
                        view.py_setitem(payload.clone_with_heap(vm), payload.clone_with_heap(vm), vm)
                            .err()
                            .unwrap()
                            .is_catchable(ExcType::TypeError)
                    );
                    assert!(
                        view.py_set_attr(&name, payload.clone_with_heap(vm), vm)
                            .err()
                            .unwrap()
                            .is_catchable(ExcType::AttributeError)
                    );
                }
            }
            // A leaked argument clone would keep this slot alive after its original owner is dropped.
            assert!(vm.heap.read_ptr(payload_id).try_entry(vm.heap).is_none());
        });
    }
}
