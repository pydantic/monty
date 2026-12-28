use std::{borrow::Cow, fmt::Write, mem};

use monty_types::MontyUuid;

use super::{Dict, LazyHeapSet, OwnedTypeRef, PyTrait, Type, TypeRef, descriptor, iter::SequenceIterator};
use crate::{
    args::{ArgValues, KwargsValues},
    boundary_uuid::create_uuid,
    builtins::{Builtins, BuiltinsFunctions, object::PyObject},
    bytecode::{CallResult, RunReentryGuard, VM},
    comparison::{RichCompareOp, RichCompareResult},
    defer_drop,
    exception_private::{ExcType, ExcTypeExt, RunError, RunResult},
    frozen::{FrozenFunction, FrozenFunctions},
    hash::{HashValue, identity_hash},
    heap::{
        BorrowedHeapReadMut, DropGuard, DropWithContext, Heap, HeapData, HeapId, HeapItem, HeapObjectRead, HeapRead,
        HeapReadMut, HeapReadOutput, heap_read_ref_as_field_mut,
    },
    intern::Interns,
    modules::{
        copy::{Memo, PyDeepCopy, deep_copy_attrs},
        dataclasses,
    },
    py_attrs::Accessor,
    py_value::PyValue,
    types::str::PyStr,
    value::Value,
};

fn phantom_object() -> Value {
    Value::PhantomObject
}

/// An instance of a user-defined class.
///
/// Holds a reference to its [`Class`](super::Class) (whose `HeapId` is the type
/// identity used by `type()`/`isinstance`) and an `attrs` [`Dict`] — the instance
/// `__dict__`. Attribute reads fall through to the class namespace for methods and
/// class variables; attribute writes only ever touch `attrs`.
// drop-lint: ignore 3 drop types::dict::Dict -- serde::Deserialize error path drops partially decoded fields on trusted snapshots.
// drop-lint: ignore drop std::option::Option<value::Value> -- serde::Deserialize error path drops partially decoded fields on trusted snapshots.
#[derive(Debug, serde::Serialize, serde::Deserialize)]
pub(crate) struct Instance {
    /// The class this is an instance of (a `HeapData::Class`).
    #[serde(rename = "C")]
    class: HeapId,
    /// Instance attributes (`__dict__`).
    #[serde(rename = "A")]
    attrs: Dict,
    /// Boundary identity, generated lazily the first time the instance crosses
    /// to the host; dumped with the heap so it stays stable across restores.
    #[serde(rename = "U")]
    uuid: Option<MontyUuid>,
    /// Native backing value for subclasses of native types (`PhantomObject` for plain instances).
    #[serde(
        rename = "N",
        default = "phantom_object",
        skip_serializing_if = "Value::is_phantom_object"
    )]
    native: Value,
}

impl Instance {
    /// Creates a new instance of `class` with the given initial attributes.
    #[must_use]
    pub fn new(class: HeapId, attrs: Dict) -> Self {
        Self {
            class,
            attrs,
            uuid: None,
            native: Value::PhantomObject,
        }
    }

    /// Creates a new instance of `class` backed by a native value.
    #[must_use]
    pub fn with_native_value(class: HeapId, native: Value) -> Self {
        Self {
            class,
            attrs: Dict::new(),
            uuid: None,
            native,
        }
    }

    /// Returns the native backing value (or `Value::PhantomObject` for plain instances).
    #[cfg(test)]
    #[must_use]
    pub(crate) fn native(&self) -> &Value {
        &self.native
    }

    /// Returns the `TypeRef` of the instance's native backing (`Type::Object` for plain instances).
    #[must_use]
    pub(crate) fn native_type(&self, heap: &Heap) -> TypeRef {
        self.native.py_type_heap(heap)
    }

    /// Visits any heap child referenced by `self.native`.
    pub(crate) fn visit_native_children(&self, mut visit: impl FnMut(HeapId)) {
        if let Value::Ref(id) = self.native {
            visit(id);
        }
    }

    /// Opens a `PyValue` view over the instance's native backing.
    pub(crate) fn native_view<'h>(&self, receiver: HeapId, vm: &VM<'h>) -> PyValue<'h> {
        if self.native.is_phantom_object() {
            PyValue::Object(PyObject::Derived(vm.heap.read_as(receiver).expect("instance receiver")))
        } else {
            self.native.py_value(vm)
        }
    }

    /// Boundary identity of the instance, generated and stored on first use
    /// so repeated crossings (and dump/restore) observe the same id. Only
    /// `HeapReader::boundary_uuid` may call this: it also indexes the new id.
    pub(crate) fn boundary_uuid(&mut self) -> MontyUuid {
        *self.uuid.get_or_insert_with(create_uuid)
    }

    /// The boundary identity, if the instance has crossed to the host.
    #[must_use]
    pub fn uuid(&self) -> Option<MontyUuid> {
        self.uuid
    }

    /// Returns the `HeapId` of the instance's class object.
    #[must_use]
    pub fn class(&self) -> HeapId {
        self.class
    }

    /// Returns a reference to the instance's attribute dict (`__dict__`).
    #[must_use]
    pub fn attrs(&self) -> &Dict {
        &self.attrs
    }
}

impl<'h> HeapObjectRead<'h, Instance> {
    /// Opens a `PyValue` view over the instance's native backing.
    pub(crate) fn native_view(&self, vm: &VM<'h>) -> PyValue<'h> {
        self.get(vm.heap).native_view(self.id(), vm)
    }

    /// Explicit `__ne__` is independent of `__eq__`. Only the default truth-tests and negates equality.
    pub(crate) fn rich_ne(&self, other: &Value, vm: &mut VM<'h>) -> RunResult<Option<RichCompareResult>> {
        match call_comparison_dunder(self.id(), "__ne__", other, vm)? {
            Some(Value::NotImplemented) => Ok(None),
            Some(result) => Ok(Some(RichCompareResult::Value(result))),
            None => match self.py_richcompare_impl(other, RichCompareOp::Eq, vm)? {
                Value::NotImplemented => Ok(None),
                result => Ok(Some(RichCompareResult::Negate(result))),
            },
        }
    }

    /// Returns a synchronous containment hook's raw result so its truth test can suspend separately.
    pub(crate) fn contains_result(&self, item: &Value, vm: &mut VM<'h>) -> RunResult<Option<Value>> {
        let class_id = self.get(vm.heap).class();
        if matches!(class_dunder(class_id, "__contains__", vm), Some(Value::None)) {
            Err(ExcType::type_error_object_not_container(&self.py_type_name(vm)))
        } else {
            let item = item.clone_with_heap(vm.heap);
            instance_call_dunder_sync(self.id(), "__contains__", Some(item), vm)
        }
    }

    /// Dispatches class-only `__iter__` for the frozen wrapper to validate after any suspension.
    pub(crate) fn call_iter(&self, vm: &mut VM<'h>) -> RunResult<CallResult> {
        let class_id = self.get(vm.heap).class();
        if let Some(member) = class_member(class_id, "__iter__", vm) {
            defer_drop!(member, vm);
            if matches!(member, Value::None) {
                Err(ExcType::type_error_not_iterable(&self.py_type_name(vm)))
            } else {
                call_member_bound(member, self.id(), ArgValues::Empty, vm)
            }
        } else if class_defines(class_id, "__getitem__", vm) {
            let iterator = SequenceIterator::new(self.id());
            vm.heap.inc_ref(self.id());
            Ok(CallResult::Value(Value::allocate(iterator, vm.heap)))
        } else {
            Err(ExcType::type_error_not_iterable(&self.py_type_name(vm)))
        }
    }

    /// Advances a user iterator through class-only lookup without imposing a synchronous boundary.
    pub(crate) fn call_next(&self, vm: &mut VM<'h>) -> RunResult<CallResult> {
        let class_id = self.get(vm.heap).class();
        if let Some(member) = class_member(class_id, "__next__", vm) {
            defer_drop!(member, vm);
            call_member_bound(member, self.id(), ArgValues::Empty, vm)
        } else {
            Err(ExcType::type_error_not_iterator(&self.py_type_name(vm)))
        }
    }
}

impl<'h> HeapRead<'h, Instance> {
    /// Allocates an instance of the same class as this one, with no attributes
    /// and without calling `__init__` — taking a counted reference to the class.
    ///
    /// What `copy` builds before filling a copy's `__dict__`; CPython's reducer
    /// path skips `__init__` the same way.
    pub(crate) fn allocate_empty_like(&self, vm: &mut VM<'h>) -> HeapId {
        let (class_id, native) = {
            let original = self.get(vm.heap);
            (original.class(), original.native.clone_with_heap(vm.heap))
        };
        vm.heap.inc_ref(class_id);
        vm.heap
            .allocate(HeapData::Instance(Box::new(Instance::with_native_value(
                class_id, native,
            ))))
    }
}

impl<'h> HeapReadMut<'h, Instance> {
    /// Borrows the inline attribute dictionary without exposing a replaceable handle.
    pub(crate) fn attrs_mut(&self) -> BorrowedHeapReadMut<'_, 'h, Dict> {
        heap_read_ref_as_field_mut!(self, Instance, attrs)
    }

    /// Sets an instance attribute, returning the previous value (if any) for the
    /// caller to drop. Takes ownership of both `name` and `value`.
    ///
    /// The entry point for an ordinary `obj.x = v`: it applies whatever the
    /// class has to say about the write — today just the `__setattr__` a
    /// `@dataclass(frozen=True)` generates — and is where a user `__setattr__`
    /// hook would be dispatched once one is. The write itself is
    /// [`set_attr_unchecked`](Self::set_attr_unchecked).
    pub fn set_attr(&self, name: Value, value: Value, vm: &mut VM<'h>) -> RunResult<Option<Value>> {
        let class_id = self.get(vm.heap).class();
        if let Some(exc) = dataclasses::frozen_assignment_error(class_id, &name, vm) {
            [name, value].drop_with(vm);
            return Err(exc);
        }
        self.set_attr_unchecked(name, value, vm)
    }

    /// Writes straight to the instance `__dict__`, skipping every check
    /// [`set_attr`](Self::set_attr) makes — the only place the write itself
    /// lives, and what both `object.__setattr__` and a `frozen=True`
    /// dataclass's generated `__init__` call. The latter has to populate an
    /// instance that `set_attr` would refuse, exactly as CPython's generated
    /// `__init__` goes through `object.__setattr__`.
    ///
    /// Whatever `set_attr` grows must stay above this line (see
    /// `limitations/classes.md`).
    pub fn set_attr_unchecked(&self, name: Value, value: Value, vm: &mut VM<'h>) -> RunResult<Option<Value>> {
        if name.as_str(vm) == Some("__class__") {
            name.drop_with(vm);
            self.assign_class(value, vm).map(|()| None)
        } else {
            self.attrs_mut().set(name, value, vm)
        }
    }

    /// `obj.__class__ = cls` transfers the class reference when `cls` uses the same native layout.
    fn assign_class(&self, value: Value, vm: &mut VM<'h>) -> RunResult<()> {
        match value {
            Value::Ref(id) if matches!(vm.heap.get(id), HeapData::Class(_)) => {
                // The instance takes over `value`'s reference to the new class.
                let class_id = value.into_ref_id().expect("matched a reference");
                let old = self.get(vm.heap).class;
                if self.get(vm.heap).native_type(vm.heap) != TypeRef::Class(class_id).native_base(vm.heap) {
                    let new = class_name(class_id, vm.heap, vm.interns);
                    let old = class_name(old, vm.heap, vm.interns);
                    Value::Ref(class_id).drop_with(vm);
                    return Err(ExcType::type_error(format!(
                        "__class__ assignment: '{new}' object layout differs from '{old}'"
                    )));
                }
                let previous = mem::replace(&mut self.get_mut(vm.heap).class, class_id);
                Value::Ref(previous).drop_with(vm);
                Ok(())
            }
            other => {
                defer_drop!(other, vm);
                Err(match TypeRef::from_value(other, vm.heap) {
                    Some(TypeRef::Native(_)) => ExcType::type_error(
                        "__class__ assignment only supported for mutable types or ModuleType subclasses",
                    ),
                    Some(class) => {
                        let new = class.name(vm.heap, vm.interns);
                        let old = class_name(self.get(vm.heap).class, vm.heap, vm.interns);
                        ExcType::type_error(format!(
                            "__class__ assignment: '{new}' object layout differs from '{old}'"
                        ))
                    }
                    None => ExcType::type_error(format!(
                        "__class__ must be set to a class, not '{}' object",
                        other.py_type_name(vm)
                    )),
                })
            }
        }
    }
}

/// Defines the one-argument numeric slots, sharing binding and `NotImplemented` handling.
macro_rules! instance_binary_slots {
    ($($method:ident => $dunder:literal,)*) => {
        $(
            fn $method(&self, other: &Value, vm: &mut VM<'h>) -> RunResult<Option<Value>> {
                if let Some(func) = class_member(self.get(vm.heap).class, $dunder, vm) {
                    let args = ArgValues::One(other.clone_with_heap(vm.heap));
                    return call_binary_dunder(self.id(), func, args, vm);
                }
                self.native_view(vm).$method(other, vm)
            }
        )*
    };
}

impl<'h> PyTrait<'h> for HeapObjectRead<'h, Instance> {
    fn py_abs_impl(&self, vm: &mut VM<'h>) -> RunResult<Option<Value>> {
        instance_call_dunder_sync(self.id(), "__abs__", None, vm)
    }

    fn py_invert_impl(&self, vm: &mut VM<'h>) -> RunResult<Option<Value>> {
        instance_call_dunder_sync(self.id(), "__invert__", None, vm)
    }

    fn py_round_impl(&self, ndigits: Option<&Value>, vm: &mut VM<'h>) -> RunResult<Option<Value>> {
        let arg = ndigits.map(|value| value.clone_with_heap(vm.heap));
        instance_call_dunder_sync(self.id(), "__round__", arg, vm)
    }

    fn py_int_impl(&self, vm: &mut VM<'h>) -> RunResult<Option<Value>> {
        call_int_dunder(self.id(), "__int__", vm)
    }

    fn py_float_impl(&self, vm: &mut VM<'h>) -> RunResult<Option<f64>> {
        if let Some(result) = instance_call_dunder_sync(self.id(), "__float__", None, vm)? {
            defer_drop!(result, vm);
            if let Value::Float(value) = result {
                Ok(Some(*value))
            } else {
                Err(ExcType::type_error_bad_dunder_return(
                    self.py_type_name(vm),
                    "__float__",
                    "a float",
                    result.py_type_name(vm),
                ))
            }
        } else {
            Ok(None)
        }
    }

    fn py_floor_impl(&self, vm: &mut VM<'h>) -> RunResult<Option<Value>> {
        instance_call_dunder_sync(self.id(), "__floor__", None, vm)
    }

    fn py_ceil_impl(&self, vm: &mut VM<'h>) -> RunResult<Option<Value>> {
        instance_call_dunder_sync(self.id(), "__ceil__", None, vm)
    }

    fn py_trunc_impl(&self, vm: &mut VM<'h>) -> RunResult<Option<Value>> {
        instance_call_dunder_sync(self.id(), "__trunc__", None, vm)
    }

    fn py_neg_impl(&self, vm: &mut VM<'h>) -> RunResult<Option<Value>> {
        instance_call_dunder_sync(self.id(), "__neg__", None, vm)
    }

    fn py_pos_impl(&self, vm: &mut VM<'h>) -> RunResult<Option<Value>> {
        instance_call_dunder_sync(self.id(), "__pos__", None, vm)
    }

    instance_binary_slots! {
        py_add_impl => "__add__",
        py_radd_impl => "__radd__",
        py_sub_impl => "__sub__",
        py_rsub_impl => "__rsub__",
        py_mul_impl => "__mul__",
        py_rmul_impl => "__rmul__",
        py_matmul_impl => "__matmul__",
        py_rmatmul_impl => "__rmatmul__",
        py_truediv_impl => "__truediv__",
        py_rtruediv_impl => "__rtruediv__",
        py_floordiv_impl => "__floordiv__",
        py_rfloordiv_impl => "__rfloordiv__",
        py_mod_impl => "__mod__",
        py_rmod_impl => "__rmod__",
        py_divmod_impl => "__divmod__",
        py_rdivmod_impl => "__rdivmod__",
        py_and_impl => "__and__",
        py_rand_impl => "__rand__",
        py_or_impl => "__or__",
        py_ror_impl => "__ror__",
        py_xor_impl => "__xor__",
        py_rxor_impl => "__rxor__",
        py_lshift_impl => "__lshift__",
        py_rlshift_impl => "__rlshift__",
        py_rshift_impl => "__rshift__",
        py_rrshift_impl => "__rrshift__",
    }

    fn py_pow_impl(&self, other: &Value, modulus: Option<&Value>, vm: &mut VM<'h>) -> RunResult<Option<Value>> {
        if let Some(result) = call_power_dunder(self.id(), "__pow__", other, modulus, vm)? {
            return Ok(Some(result));
        }
        self.native_view(vm).py_pow_impl(other, modulus, vm)
    }

    fn py_rpow_impl(&self, other: &Value, modulus: Option<&Value>, vm: &mut VM<'h>) -> RunResult<Option<Value>> {
        if let Some(result) = call_power_dunder(self.id(), "__rpow__", other, modulus, vm)? {
            return Ok(Some(result));
        }
        self.native_view(vm).py_rpow_impl(other, modulus, vm)
    }

    fn py_getitem(&self, key: &Value, vm: &mut VM<'h>) -> RunResult<Value> {
        let key = key.clone_with_heap(vm.heap);
        instance_call_dunder_sync(self.id(), "__getitem__", Some(key), vm)?
            .ok_or_else(|| ExcType::type_error_not_sub(&self.py_type_name(vm)))
    }

    fn py_setitem(&mut self, key: Value, value: Value, vm: &mut VM<'h>) -> RunResult<()> {
        match call_dunder_args_sync(self.id(), "__setitem__", ArgValues::Two(key, value), vm)? {
            Some(result) => {
                result.drop_with(vm);
                Ok(())
            }
            None => Err(ExcType::type_error_not_sub_assignment(&self.py_type_name(vm))),
        }
    }

    fn py_delitem(&self, key: Value, vm: &mut VM<'h>) -> RunResult<()> {
        if let Some(result) = instance_call_dunder_sync(self.id(), "__delitem__", Some(key), vm)? {
            result.drop_with(vm);
            Ok(())
        } else if class_defines(self.get(vm.heap).class(), "__setitem__", vm) {
            Err(ExcType::attribute_error_descriptor_hook("__delitem__"))
        } else {
            Err(ExcType::type_error_not_sub_deletion(&self.py_type_name(vm), true))
        }
    }

    fn py_call(&mut self, args: ArgValues, vm: &mut VM<'h>) -> RunResult<CallResult> {
        // A callable instance can itself be the class's __call__; bound native
        // dispatch must be guarded even when no Python frame is pushed.
        if let Err(err) = vm.enter_run_reentry() {
            args.drop_with(vm);
            return Err(err.into());
        }
        let mut guard = RunReentryGuard::new(vm);
        let vm = &mut *guard;
        let class_id = self.get(vm.heap).class();
        if let Some(member) = class_member(class_id, "__call__", vm) {
            defer_drop!(member, vm);
            call_member_bound(member, self.id(), args, vm)
        } else {
            args.drop_with(vm);
            Err(ExcType::type_error_not_callable_object(&self.py_type_name(vm)))
        }
    }

    /// Evaluates `item in self` through the class's `__contains__`.
    ///
    /// `None` leaves the caller to fall back to iteration. An explicit
    /// `__contains__ = None` instead reports that the object is not a container.
    /// Results use `py_bool_sync`, including a returned instance's truthiness hooks.
    fn py_contains_impl(&self, item: &Value, vm: &mut VM<'h>) -> RunResult<Option<bool>> {
        if let Some(result) = self.contains_result(item, vm)? {
            defer_drop!(result, vm);
            result.py_bool_sync(vm).map(Some)
        } else {
            Ok(None)
        }
    }

    /// Coerces the instance to an integer through the class's `__index__`.
    ///
    /// Validating the result here is both CPython's `__index__ returned non-int`
    /// check and what stops a class whose `__index__` returns another such
    /// instance from recursing — the caller converts a real int without
    /// re-entering the protocol.
    fn py_index_impl(&self, vm: &mut VM<'h>) -> RunResult<Option<CallResult>> {
        if class_defines(self.get(vm.heap).class(), "__index__", vm) {
            self.call_index(vm).map(Some)
        } else {
            Ok(None)
        }
    }

    fn py_type(&self, vm: &VM<'h>) -> TypeRef {
        TypeRef::Class(self.get(vm.heap).class)
    }

    fn py_len_impl(&self, vm: &mut VM<'h>) -> RunResult<Option<CallResult>> {
        if class_defines(self.get(vm.heap).class(), "__len__", vm) {
            self.call_len(vm).map(Some)
        } else {
            Ok(None)
        }
    }

    fn py_bool(&self, vm: &mut VM<'h>) -> RunResult<CallResult> {
        self.call_bool(vm)
    }

    fn py_set_attr(&mut self, name: &PyStr<'h>, value: Value, vm: &mut VM<'h>) -> RunResult<()> {
        if let Some(member) = descriptor::data_member(self.get(vm.heap).class(), name.as_str(vm), vm) {
            defer_drop!(member, vm);
            vm.heap.inc_ref(self.id());
            let object = Value::Ref(self.id());
            defer_drop!(object, vm);
            let result = descriptor::mutate(member, object, Some(value), vm)?.require_synchronous(vm)?;
            result.drop_with(vm);
            return Ok(());
        }
        let mut value_guard = DropGuard::new(value, vm);
        let name = name.clone_value(value_guard.ctx().heap);
        let (value, vm) = value_guard.into_parts();
        let old_value = self.set_attr(name, value, vm)?;
        old_value.drop_with(vm);
        Ok(())
    }

    fn py_richcompare_impl(&self, other: &Value, op: RichCompareOp, vm: &mut VM<'h>) -> RunResult<Value> {
        class_instance_richcompare(self.id(), other, op, vm)
    }

    /// Hashes an instance, following CPython's precedence: the class's
    /// `__hash__` is used, `__hash__ = None` is the unhashable opt-out, and
    /// defining `__eq__` is the same opt-out implicitly. What is left hashes by
    /// identity. A `@dataclass`-generated `__hash__` runs natively.
    fn py_hash(&self, vm: &mut VM<'h>) -> RunResult<Option<HashValue>> {
        class_instance_hash(self.id(), self.get(vm.heap).class(), vm)
    }

    /// Dispatches to the class's `__repr__`, falling back to the
    /// identity-bearing default representation. A `@dataclass`-generated one
    /// runs natively and shares `heap_ids`, so a field pointing back renders `...`.
    fn py_repr_fmt(&self, f: &mut impl Write, vm: &mut VM<'h>, heap_ids: &mut LazyHeapSet) -> RunResult<()> {
        let self_id = self.id();
        let class_id = instance_class(self_id, vm);
        if let Some(field_names) = dataclasses::generated_fields(class_id, "__repr__", vm) {
            dataclasses::dataclass_repr_fmt(self_id, &field_names, f, vm, heap_ids)
        } else if let Some(s) = instance_call_str_dunder(self_id, "__repr__", vm)? {
            defer_drop!(s, vm);
            Ok(f.write_str(s.as_str(vm).expect("__repr__ result is validated"))?)
        } else {
            self.native_view(vm).py_repr_fmt(f, vm, heap_ids)
        }
    }

    fn py_call_attr(&mut self, vm: &mut VM<'h>, attr: &PyStr<'h>, args: ArgValues) -> RunResult<CallResult> {
        instance_call_attr(self.id(), attr, args, vm)
    }

    fn py_is_iterable(&self, vm: &VM<'h>) -> bool {
        // Mirror `call_iter` without running user code. Only a missing `__iter__`
        // allows the `__getitem__` fallback. An explicit `__iter__ = None` disables iteration.
        let class = self.get(vm.heap).class;
        match class_dunder(class, "__iter__", vm) {
            Some(member) => !matches!(member, Value::None),
            None => class_defines(class, "__getitem__", vm),
        }
    }

    fn py_is_iterator(&self, vm: &VM<'h>) -> bool {
        // Plain existence, not [`class_defines_not_none`]: `__next__ = None` is
        // not an opt-out in CPython — the class stays an iterator and calling it
        // raises "'NoneType' object is not callable".
        class_defines(self.get(vm.heap).class, "__next__", vm)
    }

    /// Validates the user method's result, including after a host suspension.
    fn py_iter(&self, vm: &mut VM<'h>) -> RunResult<CallResult> {
        vm.call_frozen_exact(
            FrozenFunction::Iter,
            [
                self.clone_value(vm.heap),
                Value::from(FrozenFunctions::GetIter),
                Value::from(FrozenFunctions::ValidateIterator),
            ],
        )
    }

    fn py_next(&mut self, vm: &mut VM<'h>) -> RunResult<Option<CallResult>> {
        self.call_next(vm).map(Some)
    }

    fn py_is_context_manager(&self, vm: &VM<'h>) -> bool {
        // CPython names `__exit__` in the protocol TypeError, so that is the
        // dunder the `BeforeWith` gate checks; a class with `__exit__` but no
        // `__enter__` passes the gate and gets the "missed __enter__ method"
        // error from `py_enter` instead — matching CPython's check order.
        class_defines(self.get(vm.heap).class, "__exit__", vm)
    }

    fn py_enter(&mut self, vm: &mut VM<'h>) -> RunResult<CallResult> {
        let class_id = self.get(vm.heap).class;
        let Some(enter) = class_member(class_id, "__enter__", vm) else {
            return Err(ExcType::type_error_not_context_manager(
                class_name(class_id, vm.heap, vm.interns),
                "__enter__",
            ));
        };
        defer_drop!(enter, vm);
        // A plain-function `__enter__` runs as a real pushed frame
        // (`CallResult::FramePushed`), so — unlike `__repr__`/`__str__` — it
        // can suspend on external/OS calls; the frame's return value becomes
        // the `as` target via the normal `ReturnValue` push.
        call_member_bound(enter, self.id(), ArgValues::Empty, vm)
    }

    fn py_exit(&mut self, vm: &mut VM<'h>, exc: Option<HeapId>) -> RunResult<CallResult> {
        let class_id = self.get(vm.heap).class;
        let Some(exit) = class_member(class_id, "__exit__", vm) else {
            // The body may have deleted the class hook after the entry check.
            return Err(ExcType::attribute_error(
                class_name(class_id, vm.heap, vm.interns),
                "__exit__",
            ));
        };
        defer_drop!(exit, vm);
        // Build CPython's `(exc_type, exc_value, traceback)` triple. The type
        // is the same value the bare exception name resolves to, so the
        // idiomatic `if typ is ValueError:`
        // works inside a user `__exit__`. Monty has no traceback objects, so
        // the third slot is always `None` (see limitations/with.md).
        let (typ, val) = match exc {
            Some(exc_id) => {
                let HeapData::Exception(e) = vm.heap.get(exc_id) else {
                    // Instances only receive `Some(exc)` from `WithExceptStart`,
                    // which always passes the in-flight exception object
                    // (explicit `obj.__exit__(...)` calls go through normal
                    // method dispatch, never this trait hook).
                    unreachable!("Instance py_exit called with a non-exception heap id");
                };
                vm.heap.inc_ref(exc_id);
                (e.class().borrow().to_value(vm.heap), Value::Ref(exc_id))
            }
            None => (Value::None, Value::None),
        };
        let args = ArgValues::ArgsKargs {
            args: vec![typ, val, Value::None],
            kwargs: KwargsValues::Empty,
        };
        call_member_bound(exit, self.id(), args, vm)
    }
}

impl HeapItem for Instance {
    fn py_dec_ref_ids(&mut self, stack: &mut Vec<HeapId>) {
        stack.push(self.class);
        self.attrs.py_dec_ref_ids(stack);
        self.native.py_dec_ref_ids(stack);
    }
}

/// Call the selected value, binding native methods without allocating a bound method.
pub(crate) fn instance_call_attr<'h>(
    id: HeapId,
    attr: &PyStr<'h>,
    args: ArgValues,
    vm: &mut VM<'h>,
) -> RunResult<CallResult> {
    InstanceCallee::resolve(id, attr.as_str(vm), vm).call(id, attr, args, vm)
}

/// What `obj.name(...)` on an instance calls, owning its member, so the caller can
/// inspect the selection before the arguments leave the stack.
pub(crate) enum InstanceCallee {
    /// A descriptor whose getter produces the callable.
    Getter(Value),
    /// A method value to call with the receiver prepended.
    Method(Value, HeapId),
    /// A native accessor whose getter reads the instance's native backing.
    NativeAccessor(Accessor),
    /// A callable that takes the arguments as they are.
    Value(Value),
    /// Neither the instance nor its class provides the name.
    Missing,
}

impl InstanceCallee {
    /// Applies the shared read precedence to `name` on instance `id`.
    pub(crate) fn resolve(id: HeapId, name: &str, vm: &VM<'_>) -> Self {
        match descriptor::resolve_instance(id, name, vm) {
            descriptor::AttributeResolution::Getter(member) => Self::Getter(member.clone_with_heap(vm.heap)),
            descriptor::AttributeResolution::Method(member, receiver) => {
                Self::Method(member.clone_with_heap(vm.heap), receiver)
            }
            descriptor::AttributeResolution::NativeAccessor(accessor) => Self::NativeAccessor(accessor),
            resolution => match resolution.into_value(vm) {
                Some(callable) => Self::Value(callable),
                None => Self::Missing,
            },
        }
    }

    /// Calls the selection with `args`, raising `AttributeError` for a missing name.
    pub(crate) fn call<'h>(
        self,
        id: HeapId,
        attr: &PyStr<'h>,
        args: ArgValues,
        vm: &mut VM<'h>,
    ) -> RunResult<CallResult> {
        match self {
            Self::Getter(member) => {
                defer_drop!(member, vm);
                descriptor::call_member(member, id, args, vm)
            }
            Self::Method(member, receiver) => {
                defer_drop!(member, vm);
                vm.heap.inc_ref(receiver);
                vm.call_function(member, args.prepend(Value::Ref(receiver)))
            }
            Self::NativeAccessor(accessor) => {
                let mut pending = DropGuard::new(args, vm);
                let callable = read_native_accessor(accessor, id, pending.ctx())?;
                let (args, vm) = pending.into_parts();
                defer_drop!(callable, vm);
                vm.call_function(callable, args)
            }
            Self::Value(callable) => {
                defer_drop!(callable, vm);
                vm.call_function(callable, args)
            }
            Self::Missing => {
                args.drop_with(vm);
                Err(ExcType::attribute_error(
                    class_name(instance_class(id, vm), vm.heap, vm.interns),
                    attr.as_str(vm),
                ))
            }
        }
    }
}

/// Read the shared resolver's selection; getters run through ordinary suspendable frames.
pub(crate) fn instance_getattr<'h>(id: HeapId, attr: &PyStr<'h>, vm: &mut VM<'h>) -> RunResult<CallResult> {
    resolve_attribute(id, attr, false, vm).map(|(_, result)| result)
}

/// In call position, borrow the implicit argument from the instance instead of allocating a bound method.
/// Only a method returns an ID, and selecting it never runs Python.
#[expect(
    clippy::inline_always,
    reason = "specializing ordinary reads and calls separately speeds up Barnes-Hut"
)]
#[inline(always)]
pub(crate) fn resolve_attribute<'h>(
    id: HeapId,
    attr: &PyStr<'h>,
    for_call: bool,
    vm: &mut VM<'h>,
) -> RunResult<(Option<HeapId>, CallResult)> {
    let result = match descriptor::resolve_instance(id, attr.as_str(vm), vm) {
        descriptor::AttributeResolution::Method(member, receiver) if for_call => {
            return Ok((Some(receiver), CallResult::Value(member.clone_with_heap(vm.heap))));
        }
        descriptor::AttributeResolution::Getter(member) => {
            let member = member.clone_with_heap(vm.heap);
            defer_drop!(member, vm);
            descriptor::get(member, Some(id), instance_class(id, vm), vm)?
        }
        descriptor::AttributeResolution::NativeAccessor(accessor) => {
            CallResult::Value(read_native_accessor(accessor, id, vm)?)
        }
        resolution => resolution.into_value(vm).map(CallResult::Value).ok_or_else(|| {
            ExcType::attribute_error(class_name(instance_class(id, vm), vm.heap, vm.interns), attr.as_str(vm))
        })?,
    };
    Ok((None, result))
}

/// Result of a read that runs no Python; getters and other object types require general dispatch.
pub(crate) enum FastAttributeLookupResult {
    /// Owns the selected value, including a bound native method.
    Found(Value),
    /// The instance and its class have no such member.
    Missing,
    /// Host objects return eager values or a lazy host request, never execute a sandbox getter.
    HostLookup,
    /// Install a continuation before general lookup: it may execute or forward to a getter.
    Inconclusive,
}

/// Share read precedence with bytecode while leaving Python getters to the caller.
pub(crate) fn lookup_attribute_fast<'h>(object: &Value, attr: &PyStr<'h>, vm: &VM<'h>) -> FastAttributeLookupResult {
    let Value::Ref(id) = object else {
        return FastAttributeLookupResult::Inconclusive;
    };

    match vm.heap.get(*id) {
        HeapData::HostClass(_) | HeapData::HostClassType(_) => FastAttributeLookupResult::HostLookup,
        HeapData::Instance(_) => match descriptor::resolve_instance(*id, attr.as_str(vm), vm) {
            descriptor::AttributeResolution::Getter(_) | descriptor::AttributeResolution::NativeAccessor(_) => {
                FastAttributeLookupResult::Inconclusive
            }
            resolution => match resolution.into_value(vm) {
                Some(value) => FastAttributeLookupResult::Found(value),
                None => FastAttributeLookupResult::Missing,
            },
        },
        _ => FastAttributeLookupResult::Inconclusive,
    }
}

/// Native consumers use the same resolver, requiring getters to complete synchronously.
pub(crate) fn instance_attr(id: HeapId, name: &str, vm: &mut VM<'_>) -> RunResult<Option<Value>> {
    match descriptor::resolve_instance(id, name, vm) {
        descriptor::AttributeResolution::Getter(member) => {
            let member = member.clone_with_heap(vm.heap);
            defer_drop!(member, vm);
            descriptor::get(member, Some(id), instance_class(id, vm), vm)?
                .require_synchronous(vm)
                .map(Some)
        }
        descriptor::AttributeResolution::NativeAccessor(accessor) => read_native_accessor(accessor, id, vm).map(Some),
        resolution => Ok(resolution.into_value(vm)),
    }
}

/// Produces `repr(instance)`, dispatching to a user `__repr__` if the class
/// defines one, otherwise the default `<ClassName object at 0x..>`.
pub(crate) fn instance_repr(self_id: HeapId, vm: &mut VM<'_>) -> RunResult<Value> {
    let HeapReadOutput::Instance(instance) = vm.heap.read(self_id) else {
        unreachable!("instance_repr called on non-instance heap value")
    };
    instance.py_repr(vm)
}

/// Produces `str(instance)`, dispatching to a user `__str__` if defined, else
/// falling back to `repr` (which itself falls back to the default).
pub(crate) fn instance_str(self_id: HeapId, vm: &mut VM<'_>) -> RunResult<Value> {
    match instance_call_str_dunder(self_id, "__str__", vm)? {
        Some(s) => Ok(s),
        None => instance_repr(self_id, vm),
    }
}

/// Calls a user-defined string dunder (`__repr__`/`__str__`) on the instance and
/// validates that it returned a `str`.
///
/// Returns `Ok(None)` if the class does not define the dunder (caller uses the
/// default). The method runs to completion synchronously via `evaluate_function`,
/// so — unlike `__init__` — it cannot suspend on external/OS calls (see
/// `limitations/classes.md`). Recursion (e.g. a `__repr__` that reprs `self`)
/// re-enters the VM on the *Rust* stack; `evaluate_function`'s re-entry guard
/// bounds it with a catchable `RecursionError` — lower than CPython's depth for
/// deep-but-finite chains, a documented divergence (`limitations/classes.md`).
pub(crate) fn instance_call_str_dunder(
    self_id: HeapId,
    dunder: &'static str,
    vm: &mut VM<'_>,
) -> RunResult<Option<Value>> {
    let Some(result) = instance_call_dunder_sync(self_id, dunder, None, vm)? else {
        return Ok(None);
    };
    // CPython requires `__repr__`/`__str__` to return a `str`; reject any other
    // type with the same TypeError, dropping the offending return value.
    if result.is_str(vm.heap) {
        Ok(Some(result))
    } else {
        defer_drop!(result, vm);
        Err(ExcType::type_error_bad_dunder_return(
            class_name(instance_class(self_id, vm), vm.heap, vm.interns),
            dunder,
            "a str",
            result.py_type_name(vm),
        ))
    }
}

/// Calls a zero- or one-argument dunder using class-only lookup and descriptor binding.
/// Returns `Ok(None)` if absent, consuming `arg` on every path.
/// Runs synchronously via `evaluate_function`: external/OS calls cannot suspend,
/// unlike `__call__` and `__enter__` via [`call_member_bound`].
pub(crate) fn instance_call_dunder_sync(
    self_id: HeapId,
    dunder: &'static str,
    arg: Option<Value>,
    vm: &mut VM<'_>,
) -> RunResult<Option<Value>> {
    let args = arg.map_or(ArgValues::Empty, ArgValues::One);
    call_dunder_args_sync(self_id, dunder, args, vm)
}

/// Validates integer conversion results, normalizing the permitted bool subclass.
fn call_int_dunder(self_id: HeapId, dunder: &'static str, vm: &mut VM<'_>) -> RunResult<Option<Value>> {
    instance_call_dunder_sync(self_id, dunder, None, vm)?
        .map(|result| {
            let owner = class_name(instance_class(self_id, vm), vm.heap, vm.interns);
            validate_int_result(result, dunder, &owner, vm)
        })
        .transpose()
}

/// Validates integer protocol results without invoking another conversion hook.
pub(crate) fn validate_int_result(result: Value, dunder: &str, owner: &str, vm: &mut VM<'_>) -> RunResult<Value> {
    if let Value::Bool(b) = result {
        Ok(Value::Int(i64::from(b)))
    } else if matches!(result, Value::Int(_) | Value::InternLongInt(_))
        || matches!(&result, Value::Ref(id) if matches!(vm.heap.get(*id), HeapData::LongInt(_)))
    {
        Ok(result)
    } else {
        defer_drop!(result, vm);
        let got = result.py_type_name(vm);
        Err(ExcType::type_error_bad_dunder_return(owner, dunder, "an int", got))
    }
}

/// Calls a synchronous special method, consuming its arguments even when absent.
fn call_dunder_args_sync(
    self_id: HeapId,
    dunder: &'static str,
    args: ArgValues,
    vm: &mut VM<'_>,
) -> RunResult<Option<Value>> {
    let class_id = instance_class(self_id, vm);
    if let Some(func) = class_member(class_id, dunder, vm) {
        call_dunder_member(self_id, func, args, vm).map(Some)
    } else {
        args.drop_with(vm);
        Ok(None)
    }
}

/// Reads a native accessor against an instance's native backing without leaking a refcount.
fn read_native_accessor(accessor: Accessor, id: HeapId, vm: &mut VM<'_>) -> RunResult<Value> {
    let mut view = PyValue::from_heap(id, vm.heap).into_native(vm);
    (accessor.get)(&mut view, vm)
}

/// Numeric binary slots alone translate `NotImplemented` into reflected fallback.
fn call_binary_dunder(self_id: HeapId, func: Value, args: ArgValues, vm: &mut VM<'_>) -> RunResult<Option<Value>> {
    Ok(match call_dunder_member(self_id, func, args, vm)? {
        Value::NotImplemented => None,
        result => Some(result),
    })
}

/// Passes a power slot its original operands, omitting a `None` modulus.
fn call_power_dunder(
    self_id: HeapId,
    dunder: &'static str,
    other: &Value,
    modulus: Option<&Value>,
    vm: &mut VM<'_>,
) -> RunResult<Option<Value>> {
    let class_id = instance_class(self_id, vm);
    let Some(func) = class_member(class_id, dunder, vm) else {
        return Ok(None);
    };
    let other = other.clone_with_heap(vm.heap);
    let args = match modulus {
        Some(modulus) => ArgValues::Two(other, modulus.clone_with_heap(vm.heap)),
        None => ArgValues::One(other),
    };
    call_binary_dunder(self_id, func, args, vm)
}

/// As [`instance_call_dunder_sync`], but a `None` member counts as absent.
///
/// `copy` reads its hooks with `getattr(..., None)` and calls whatever it gets
/// back only `if copier is not None`, so a class writing `__copy__ = None`
/// opts out and falls back to the ordinary attribute copy. Separate from
/// `instance_call_dunder_sync` because everywhere else a `None` member is a
/// value in its own right — a `None` `__iter__` opts a class out of iteration
/// rather than leaving it undefined (see [`instance_defines_iter`]).
pub(crate) fn instance_call_copy_hook(
    self_id: HeapId,
    dunder: &'static str,
    arg: Option<Value>,
    vm: &mut VM<'_>,
) -> RunResult<Option<Value>> {
    let class_id = instance_class(self_id, vm);
    match class_member(class_id, dunder, vm) {
        Some(Value::None) | None => {
            arg.drop_with(vm);
            Ok(None)
        }
        Some(func) => call_dunder_member(self_id, func, arg.map_or(ArgValues::Empty, ArgValues::One), vm).map(Some),
    }
}

/// Invokes an already-looked-up dunder member, whose reference it takes.
fn call_dunder_member(self_id: HeapId, func: Value, args: ArgValues, vm: &mut VM<'_>) -> RunResult<Value> {
    defer_drop!(func, vm);
    call_member_bound(func, self_id, args, vm)?.require_synchronous(vm)
}

/// Whether `self_id` is an instance whose class has an `__iter__` member —
/// including a `None` one, which opts the class out of iteration.
///
/// The distinction is CPython's `tp_iter`-is-non-NULL test, which only the
/// unpack error message needs (see `unpack_type_error`); everywhere else the
/// question is [`HeapObjectRead::py_is_iterable`].
pub(crate) fn instance_defines_iter(self_id: HeapId, vm: &VM<'_>) -> bool {
    match vm.heap.get(self_id) {
        HeapData::Instance(inst) => class_defines(inst.class, "__iter__", vm),
        _ => false,
    }
}

/// Whether `class_id` or a class it inherits from defines `dunder`, without cloning it out.
///
/// Special-method lookup goes through the class only, never the instance
/// `__dict__`, matching CPython's lookup for implicit invocations. A slot whose
/// `None` value opts the class out of the protocol wants
/// [`class_defines_not_none`] instead.
pub(crate) fn class_defines(class_id: HeapId, dunder: &str, vm: &VM<'_>) -> bool {
    class_dunder(class_id, dunder, vm).is_some()
}

/// Whether `class_id` defines `dunder` as something other than `None`.
///
/// `__iter__ = None` and `__contains__ = None` are explicit protocol opt-outs:
/// CPython's `slot_tp_iter` / `slot_sq_contains` reject a `None` member with the
/// same error as an absent one rather than calling it. This is per-slot, not
/// general — `__next__ = None` keeps the class an iterator (see
/// [`HeapObjectRead::py_is_iterator`]), so use [`class_defines`] there.
pub(crate) fn class_defines_not_none(class_id: HeapId, dunder: &str, vm: &VM<'_>) -> bool {
    matches!(class_dunder(class_id, dunder, vm), Some(member) if !matches!(member, Value::None))
}

/// Borrows a dunder from `class_id`'s namespace or its ancestors', or `None` if absent.
///
/// Backs the existence checks above without the `clone_with_heap` that
/// [`class_member`] pays to hand out an owned value. Callers needing to tell a
/// `None` member apart from an absent one — CPython's `has_explicit_hash` does
/// — want this rather than either check.
pub(crate) fn class_dunder<'v>(class_id: HeapId, dunder: &str, vm: &'v VM<'_>) -> Option<&'v Value> {
    class_lookup(class_id, dunder, vm.heap, vm.interns)
}

/// Borrows `name` from `class_id`'s own namespace, ignoring inherited members.
///
/// What the dataclass installer checks before generating a method, and what a
/// dump upgrade reads before any VM exists.
pub(crate) fn namespace_member<'v>(
    class_id: HeapId,
    name: &str,
    heap: &'v Heap,
    interns: &Interns,
) -> Option<&'v Value> {
    match heap.get(class_id) {
        HeapData::Class(class) => class.namespace().get_by_str(name, heap, interns),
        _ => None,
    }
}

/// Borrows `name` from `class_id`'s namespace or, failing that, from the
/// classes it inherits from in MRO order: CPython's `_PyType_Lookup`.
pub(crate) fn class_lookup<'v>(class_id: HeapId, name: &str, heap: &'v Heap, interns: &Interns) -> Option<&'v Value> {
    match heap.get(class_id) {
        HeapData::Class(class) => class.lookup(name, heap, interns),
        _ => None,
    }
}

/// Whether `rhs` is an instance of a strict subclass of `lhs`'s class, so its
/// side of an operator runs first, as in CPython. With a `dunder`, the subclass
/// must also resolve it to a different member than `lhs`'s class does
/// (CPython's `method_is_overloaded`), the rule for reflected binary operators.
///
/// Runs on every binary operator, so the immediate-operand case is an inlined
/// tag check and the class lookup stays out of line.
#[inline]
pub(crate) fn subclass_overrides(lhs: &Value, rhs: &Value, dunder: Option<&str>, vm: &VM<'_>) -> bool {
    if let Some(instance) = rhs.get_as::<Instance>(vm.heap)
        && !instance.native.is_phantom_object()
        && instance.native_type(vm.heap) == lhs.py_type_heap(vm.heap)
    {
        return dunder.is_none_or(|name| class_defines(instance.class, name, vm));
    }
    match (lhs, rhs) {
        (Value::Ref(lhs_id), Value::Ref(rhs_id)) => heap_subclass_overrides(*lhs_id, *rhs_id, dunder, vm),
        _ => false,
    }
}

/// The heap half of [`subclass_overrides`]: both operands must be instances.
#[inline(never)]
fn heap_subclass_overrides(lhs_id: HeapId, rhs_id: HeapId, dunder: Option<&str>, vm: &VM<'_>) -> bool {
    let (HeapData::Instance(lhs), HeapData::Instance(rhs)) = (vm.heap.get(lhs_id), vm.heap.get(rhs_id)) else {
        return false;
    };
    let (lhs_class, rhs_class) = (lhs.class, rhs.class);
    if lhs_class == rhs_class || !TypeRef::Class(rhs_class).is_subclass_of(TypeRef::Class(lhs_class), vm.heap) {
        return false;
    }
    match dunder {
        None => true,
        Some(dunder) => match class_lookup(rhs_class, dunder, vm.heap, vm.interns) {
            Some(rhs_member) => {
                class_lookup(lhs_class, dunder, vm.heap, vm.interns).is_none_or(|lhs_member| !lhs_member.is(rhs_member))
            }
            None => false,
        },
    }
}

/// Returns the `HeapId` of `self_id`'s class object.
pub(crate) fn instance_class(self_id: HeapId, vm: &VM<'_>) -> HeapId {
    match vm.heap.get(self_id) {
        HeapData::Instance(inst) => inst.class,
        HeapData::Exception(exc) => match exc.class {
            OwnedTypeRef::Class(id) => id,
            OwnedTypeRef::Native(_) => unreachable!("instance_class called on native exception"),
        },
        _ => unreachable!("instance_class called on non-instance heap value"),
    }
}

/// Dispatches rich comparison dunders for a user-class instance (including
/// class-backed `PyException`), falling back to identity equality for `==`.
pub(crate) fn class_instance_richcompare(
    self_id: HeapId,
    other: &Value,
    op: RichCompareOp,
    vm: &mut VM<'_>,
) -> RunResult<Value> {
    if op == RichCompareOp::Ne {
        return match rich_ne_id(self_id, other, vm)? {
            Some(result) => result.into_value(vm),
            None => Ok(Value::NotImplemented),
        };
    }
    let result = if op == RichCompareOp::Eq {
        instance_user_eq(self_id, other, vm)?
    } else {
        call_comparison_dunder(self_id, op.dunder(), other, vm)?
    };
    if let Some(result) = result {
        Ok(result)
    } else if let Some(instance) = vm.heap.read_as::<Instance>(self_id) {
        instance.native_view(vm).py_richcompare_impl(other, op, vm)
    } else if op == RichCompareOp::Eq {
        if matches!(other, Value::Ref(id) if *id == self_id) {
            Ok(Value::Bool(true))
        } else {
            Ok(Value::NotImplemented)
        }
    } else {
        Ok(Value::NotImplemented)
    }
}

/// Shared `!=` implementation for class instances and class-backed exceptions.
pub(crate) fn rich_ne_id(self_id: HeapId, other: &Value, vm: &mut VM<'_>) -> RunResult<Option<RichCompareResult>> {
    if let Some(result) = call_comparison_dunder(self_id, "__ne__", other, vm)? {
        if matches!(result, Value::NotImplemented) {
            result.drop_with(vm);
        } else {
            return Ok(Some(RichCompareResult::Value(result)));
        }
    }
    match instance_user_eq(self_id, other, vm)? {
        Some(eq_result) if !matches!(eq_result, Value::NotImplemented) => {
            Ok(Some(RichCompareResult::Negate(eq_result)))
        }
        Some(not_impl) => {
            not_impl.drop_with(vm);
            Ok(None)
        }
        None => {
            if let Some(instance) = vm.heap.read_as::<Instance>(self_id) {
                match instance
                    .native_view(vm)
                    .py_richcompare_impl(other, RichCompareOp::Eq, vm)?
                {
                    Value::NotImplemented => Ok(None),
                    result => Ok(Some(RichCompareResult::Negate(result))),
                }
            } else if matches!(other, Value::Ref(id) if *id == self_id) {
                Ok(Some(RichCompareResult::Value(Value::Bool(false))))
            } else {
                Ok(None)
            }
        }
    }
}

/// Shared `__hash__` dispatch for class instances and class-backed exceptions.
pub(crate) fn class_instance_hash(self_id: HeapId, class_id: HeapId, vm: &mut VM<'_>) -> RunResult<Option<HashValue>> {
    if let Some(field_names) = dataclasses::generated_fields(class_id, "__hash__", vm) {
        dataclasses::dataclass_hash(self_id, &field_names, vm).map(Some)
    } else if class_defines(class_id, "__hash__", vm) {
        if class_defines_not_none(class_id, "__hash__", vm) {
            instance_user_hash(self_id, vm)
        } else {
            Ok(None)
        }
    } else if class_defines(class_id, "__eq__", vm) {
        // CPython's `type` sets `__hash__ = None` whenever `__eq__` is defined.
        Ok(None)
    } else if let Some(instance) = vm.heap.read_as::<Instance>(self_id) {
        instance.native_view(vm).py_hash(vm)
    } else {
        Ok(Some(identity_hash(self_id)))
    }
}

/// Dispatches the class's `__eq__`, or `Ok(None)` when it is absent.
///
/// The user's value is preserved so direct equality can return it unchanged;
/// callers interpret `NotImplemented` according to their comparison mode. A
/// `@dataclass`-generated `__eq__` runs natively rather than through a call.
fn instance_user_eq(self_id: HeapId, other: &Value, vm: &mut VM<'_>) -> RunResult<Option<Value>> {
    let class_id = instance_class(self_id, vm);
    if let Some(field_names) = dataclasses::generated_fields(class_id, "__eq__", vm) {
        let equal = dataclasses::dataclass_eq(self_id, &field_names, other, vm)?;
        Ok(Some(equal.map_or(Value::NotImplemented, Value::Bool)))
    } else {
        call_comparison_dunder(self_id, "__eq__", other, vm)
    }
}

/// Calls a comparison slot under a stack guard even if its callable never pushes a frame.
fn call_comparison_dunder(
    self_id: HeapId,
    dunder: &'static str,
    other: &Value,
    vm: &mut VM<'_>,
) -> RunResult<Option<Value>> {
    let class_id = instance_class(self_id, vm);
    if let Some(member) = class_member(class_id, dunder, vm) {
        defer_drop!(member, vm);
        vm.heap.tracker().check_time()?;
        vm.evaluate_call(|vm| {
            let args = ArgValues::One(other.clone_with_heap(vm.heap));
            call_member_bound(member, self_id, args, vm)
        })
        .map(Some)
    } else {
        Ok(None)
    }
}

/// Dispatches a user-defined `__hash__`, enforcing CPython's integer-return
/// contract. Only reached once the class is known to define a non-`None`
/// `__hash__`, so an absent member is an internal error.
fn instance_user_hash(self_id: HeapId, vm: &mut VM<'_>) -> RunResult<Option<HashValue>> {
    let Some(result) = instance_call_dunder_sync(self_id, "__hash__", None, vm)? else {
        return Err(RunError::internal(
            "instance_user_hash: __hash__ vanished from the class",
        ));
    };
    defer_drop!(result, vm);
    // CPython accepts any int (bool included, as an int subclass) and rejects
    // everything else before the value is ever used as a hash.
    if matches!(result.py_type(vm).native(), Some(Type::Int | Type::Bool)) {
        result.py_hash(vm)
    } else {
        Err(ExcType::type_error(format!(
            "__hash__ method should return an integer, not {}",
            result.py_type_name(vm)
        )))
    }
}

/// Looks up a member through the class's MRO and clones it out, or `None` if absent.
pub(crate) fn class_member(class_id: HeapId, name: &str, vm: &VM<'_>) -> Option<Value> {
    class_lookup(class_id, name, vm.heap, vm.interns).map(|v| v.clone_with_heap(vm.heap))
}

/// Returns a class object's name for error messages / repr.
///
/// Takes `heap` + `interns` rather than a `&VM` so heap-only contexts (e.g.
/// `Type::name`) can resolve names. The result borrows only the interner —
/// interned names are `Cow::Borrowed`, while heap-owned names (classes created
/// by the 3-arg `type()` form) are cloned into `Cow::Owned` here, so either way
/// the result survives subsequent heap mutation.
///
/// # Panics
/// If `class_id` does not refer to a `Class` heap entry — every producer of a
/// class id (`Instance.class`, class values) guarantees it does, so this is a
/// programmer-error tripwire.
pub(crate) fn class_name<'i>(class_id: HeapId, heap: &Heap, interns: &'i Interns) -> Cow<'i, str> {
    match heap.get(class_id) {
        HeapData::Class(class) => class.name().to_cow(heap, interns),
        _ => unreachable!("class_name called with a non-class heap id"),
    }
}

/// Binds a class member before invoking an ordinary or implicit special method.
pub(crate) fn call_member_bound(
    member: &Value,
    self_id: HeapId,
    args: ArgValues,
    vm: &mut VM<'_>,
) -> RunResult<CallResult> {
    if matches!(vm.heap.get(self_id), HeapData::Instance(_) | HeapData::Exception(_)) && descriptor::has_get(member, vm)
    {
        descriptor::call_member(member, self_id, args, vm)
    } else if is_method_value(member, vm) {
        vm.heap.inc_ref(self_id);
        vm.call_function(member, args.prepend(Value::Ref(self_id)))
    } else {
        vm.call_function(member, args)
    }
}

/// What a function found on an instance's class binds to: the instance, except
/// for the implicit staticmethod `__new__` (nothing) and the implicit
/// classmethod `__init_subclass__` (the class).
pub(crate) fn implicit_receiver(attr: &str, self_id: HeapId, class_id: HeapId) -> Option<HeapId> {
    match attr {
        "__new__" => None,
        "__init_subclass__" => Some(class_id),
        _ => Some(self_id),
    }
}

/// Whether a value is a user-defined function (so it should bind `self` when
/// accessed as a method). Class variables that are not functions are returned
/// unbound.
pub(crate) fn is_method_value(value: &Value, vm: &VM<'_>) -> bool {
    match value {
        Value::DefFunction(_) => true,
        // `BaseException.__init__` keeps its builtin identity for dump compatibility
        // while still binding `self` when stored on a class (e.g. `__init__ = BaseException.__init__`).
        Value::Builtin(Builtins::Function(BuiltinsFunctions::BaseExceptionInit)) => true,
        Value::Ref(id) => is_heap_method(vm.heap.get(*id)),
        _ => false,
    }
}

fn is_heap_method(data: &HeapData) -> bool {
    // Partial and cache wrappers bind the instance after arguments they already carry.
    matches!(
        data,
        HeapData::Closure(_)
            | HeapData::FunctionDefaults(_)
            | HeapData::Partial(_)
            | HeapData::LruCache(_)
            | HeapData::DataclassMethod(_)
    )
}

impl<'h> PyDeepCopy<'h> for HeapRead<'h, Instance> {
    /// Copies a class instance: `__deepcopy__` when the class defines one, else
    /// a new instance with a deep-copied `__dict__` and no `__init__` call —
    /// which is what CPython's reducer path does too.
    #[inline(never)]
    fn py_deep_copy(&self, source: &Value, memo: &mut Memo, vm: &mut VM<'h>) -> RunResult<Value> {
        let id = source.ref_id().expect("a deep copy starts from a heap value");
        if let Some(copy) = instance_call_copy_hook(id, "__deepcopy__", Some(memo.dict_value(vm)), vm)? {
            Ok(copy)
        } else {
            let copy_id = self.allocate_empty_like(vm);
            deep_copy_attrs(id, copy_id, source, memo, vm)
        }
    }
}

#[cfg(test)]
mod tests {
    use std::fmt;

    use monty_types::{CompileOptions, PrintWriter, ResourceTracker};

    use super::*;
    use crate::{bytecode::FrameExit, heap::TrackedHeap, run::Executor};

    struct FailingWriter;

    impl Write for FailingWriter {
        fn write_str(&mut self, _text: &str) -> fmt::Result {
            Err(fmt::Error)
        }
    }

    #[test]
    fn repr_propagates_writer_errors() {
        for source in [
            "class Example:\n    def __repr__(self):\n        return 'result'\nExample()",
            "[].append",
        ] {
            assert_repr_write_fails(source);
        }
    }

    fn assert_repr_write_fails(source: &str) {
        let mut executor = Executor::new(source.to_owned(), "test.py", Vec::new(), CompileOptions::default()).unwrap();
        let mut heap = TrackedHeap::new(16, ResourceTracker::default());
        let mut state = executor.execution_state();

        heap.with(&mut (&mut executor, &mut state), |reader, (executor, state)| {
            let vm = &mut VM::new(
                state,
                &mut executor.tables,
                &executor.program,
                reader,
                PrintWriter::Disabled,
            );
            let FrameExit::Return(value) = vm.run_external().unwrap() else {
                unreachable!("the program returns its instance")
            };
            defer_drop!(value, vm);
            assert!(
                value
                    .py_repr_fmt(&mut FailingWriter, vm, &mut LazyHeapSet::default())
                    .is_err()
            );
        });
        state.drop_with(&mut heap);
    }

    #[test]
    fn plain_instances_keep_their_dump_encoding() {
        #[derive(serde::Serialize)]
        struct PlainInstance {
            #[serde(rename = "C")]
            class: HeapId,
            #[serde(rename = "A")]
            attrs: Dict,
            #[serde(rename = "U")]
            uuid: Option<MontyUuid>,
        }

        let legacy = PlainInstance {
            class: HeapId::from_index(3),
            attrs: Dict::new(),
            uuid: None,
        };
        let encoded = minicbor_serde::to_vec(&legacy).expect("serialize legacy instance");
        let restored: Instance = minicbor_serde::from_slice(&encoded).expect("deserialize legacy instance");
        assert!(restored.native().is_phantom_object());
        let reencoded = minicbor_serde::to_vec(&restored).expect("re-serialize instance");
        assert_eq!(encoded, reencoded);
    }

    #[test]
    fn teardown_visits_each_owned_reference_once() {
        let class = HeapId::from_index(1);
        let backing = HeapId::from_index(2);
        let mut instance = Instance::with_native_value(class, Value::Ref(backing));
        let mut stack = Vec::new();
        instance.py_dec_ref_ids(&mut stack);
        assert_eq!(stack, vec![class, backing]);
    }

    #[test]
    fn gc_visitor_includes_native_child() {
        let class = HeapId::from_index(1);
        let backing = HeapId::from_index(2);
        let mut instance = Instance::with_native_value(class, Value::Ref(backing));
        let mut children = Vec::new();
        instance.visit_native_children(|id| children.push(id));
        assert_eq!(children, vec![backing]);
        instance.py_dec_ref_ids(&mut Vec::new());

        let plain = Instance::new(class, Dict::new());
        let mut plain_children = Vec::new();
        plain.visit_native_children(|id| plain_children.push(id));
        assert_eq!(plain_children, []);

        let immediate = Instance::with_native_value(class, Value::Int(42));
        let mut imm_children = Vec::new();
        immediate.visit_native_children(|id| imm_children.push(id));
        assert_eq!(imm_children, []);
    }
}
