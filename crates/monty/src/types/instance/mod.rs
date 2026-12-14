//! Instance allocation, attribute access, and Python protocol dispatch.

use std::{borrow::Cow, fmt::Write, mem};

use monty_types::MontyUuid;

use super::{Dict, LazyHeapSet, PyTrait, Type, TypeRef, descriptor};
use crate::{
    args::{ArgValues, KwargsValues},
    boundary_uuid::create_uuid,
    builtins::{Builtins, object::PyObject},
    bytecode::{CallResult, RunReentryGuard, VM},
    defer_drop,
    exception_private::{ExcType, ExcTypeExt, RunError, RunResult},
    expressions::CmpOperator,
    frozen::{FrozenFunction, FrozenFunctions},
    hash::HashValue,
    heap::{
        BorrowedHeapReadMut, DropGuard, DropWithContext, Heap, HeapData, HeapId, HeapItem, HeapObjectRead, HeapRead,
        HeapReadMut, HeapReadOutput, heap_read_ref_as_field_mut,
    },
    intern::Interns,
    modules::{
        ModuleFunctions,
        copy::{Memo, PyDeepCopy, deep_copy_attrs},
        dataclasses,
    },
    py_attrs::{self, AttrDef},
    py_value::PyValue,
    types::str::PyStr,
    value::Value,
};

/// An instance of a user-defined class.
///
/// The class determines Python type identity and method resolution. Instance
/// attributes live in `__dict__`, and the native base determines the payload layout.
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
    /// Native constructor result, or `PhantomObject` for an ordinary instance.
    #[serde(
        rename = "N",
        default = "phantom_object",
        skip_serializing_if = "Value::is_phantom_object"
    )]
    native: Value,
}

fn phantom_object() -> Value {
    Value::PhantomObject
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

    /// Takes ownership of the class reference and its native constructor result.
    pub(crate) fn with_native_value(class: HeapId, native: Value) -> Self {
        Self {
            native,
            ..Self::new(class, Dict::new())
        }
    }

    /// An inherited object slot uses the enclosing instance as its receiver.
    fn native_view<'h>(&self, receiver: HeapId, vm: &VM<'h>) -> PyValue<'h> {
        match &self.native {
            Value::PhantomObject => {
                PyValue::Object(PyObject::Derived(vm.heap.read_as(receiver).expect("instance receiver")))
            }
            native => native.py_value(vm),
        }
    }

    /// Borrows the stored value for typed heap access without method lookup.
    pub(crate) fn native(&self) -> &Value {
        &self.native
    }

    /// The backing list has its own heap identity for native mutations and iteration.
    pub(crate) fn native_list(&self, heap: &Heap) -> Option<HeapId> {
        self.native
            .ref_id()
            .filter(|id| matches!(heap.get(*id), HeapData::List(_)))
    }

    /// Borrows the exact string regardless of how its text is stored.
    pub(crate) fn native_str(&self, heap: &Heap) -> Option<&Value> {
        (self.native_type(heap) == Type::Str).then_some(&self.native)
    }

    /// Returns the stored layout used to check whether a `__class__` assignment is compatible.
    pub(crate) fn native_type(&self, heap: &Heap) -> TypeRef {
        self.native.py_type_heap(heap)
    }

    /// Visits native payload references. The heap traces the class and attributes separately.
    pub(crate) fn visit_native_children(&self, mut visit: impl FnMut(HeapId)) {
        if let Some(id) = self.native.ref_id() {
            visit(id);
        }
    }

    /// Boundary identity of the instance, generated and stored on first use
    /// so repeated crossings (and dump/restore) observe the same id. Only
    /// `Heap::boundary_uuid` may call this: it also indexes the new id.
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
    /// Opens the receiver for an inherited native implementation after resolving Python overrides.
    /// Keep the original instance for calls to Python code.
    pub(crate) fn native_view(&self, vm: &VM<'h>) -> PyValue<'h> {
        self.get(vm.heap).native_view(self.id(), vm)
    }

    /// Python power methods see the original operands, including an explicit modulus.
    fn power_slot(
        &self,
        name: &'static str,
        other: &Value,
        modulus: Option<&Value>,
        vm: &mut VM<'h>,
        native_slot: impl FnOnce(PyValue<'h>, &Value, Option<&Value>, &mut VM<'h>) -> RunResult<Option<Value>>,
    ) -> RunResult<Option<Value>> {
        if let Some(func) = class_member(self.get(vm.heap).class, name, vm) {
            let other = other.clone_with_heap(vm.heap);
            let args = match modulus {
                Some(m) => ArgValues::Two(other, m.clone_with_heap(vm.heap)),
                None => ArgValues::One(other),
            };
            return call_binary_dunder(self.id(), func, args, vm);
        }
        let rhs = other.numeric_backing(vm.heap);
        defer_drop!(rhs, vm);
        let m = modulus.and_then(|m| m.numeric_backing(vm.heap));
        defer_drop!(m, vm);
        native_slot(
            self.native_view(vm),
            rhs.as_ref().unwrap_or(other),
            m.as_ref().or(modulus),
            vm,
        )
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
        } else if !self.get(vm.heap).native.is_phantom_object() {
            self.native_view(vm).py_iter(vm)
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
    /// Allocates an instance of the same class and copies its native payload.
    /// The empty `__dict__` lets deepcopy memoize the instance before visiting its attributes.
    pub(crate) fn allocate_empty_like(&self, vm: &mut VM<'h>) -> HeapId {
        let original = self.get(vm.heap);
        let class_id = original.class();
        vm.heap.inc_ref(class_id);
        let native = if original.native_list(vm.heap).is_some() {
            Value::allocate(super::List::default(), vm.heap)
        } else {
            original.native.clone_with_heap(vm.heap)
        };
        let copy = Instance::with_native_value(class_id, native);
        vm.heap.allocate(HeapData::Instance(Box::new(copy)))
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

    /// Reassigns `__class__` when the new class uses the instance’s existing native layout.
    fn assign_class(&self, value: Value, vm: &mut VM<'h>) -> RunResult<()> {
        match value {
            Value::Ref(id) if matches!(vm.heap.get(id), HeapData::Class(_)) => {
                let old = self.get(vm.heap).class;
                if self.get(vm.heap).native_type(vm.heap) != TypeRef::Class(id).native_base(vm.heap) {
                    let msg = format!(
                        "__class__ assignment: '{}' object layout differs from '{}'",
                        class_name(id, vm.heap, vm.interns),
                        class_name(old, vm.heap, vm.interns)
                    );
                    value.drop_with(vm);
                    return Err(ExcType::type_error(msg));
                }
                // The instance takes over `value`'s reference to the new class.
                let class_id = value.into_ref_id().expect("matched a reference");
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

/// A Python override returning NotImplemented declines the operation.
/// Only a missing override falls back to the inherited native slot.
fn call_binary_dunder(self_id: HeapId, func: Value, args: ArgValues, vm: &mut VM<'_>) -> RunResult<Option<Value>> {
    Ok(match call_dunder_member(self_id, func, args, vm)? {
        Value::NotImplemented => None,
        result => Some(result),
    })
}

macro_rules! instance_unary_slots {
    ($($method:ident => $dunder:literal,)*) => {
        $(
            fn $method(&self, vm: &mut VM<'h>) -> RunResult<Option<Value>> {
                if let Some(result) = instance_call_dunder_sync(self.id(), $dunder, None, vm)? {
                    Ok(Some(result))
                } else {
                    self.native_view(vm).$method(vm)
                }
            }
        )*
    };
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
                let rhs = other.numeric_backing(vm.heap);
                defer_drop!(rhs, vm);
                self.native_view(vm).$method(rhs.as_ref().unwrap_or(other), vm)
            }
        )*
    };
}

impl<'h> PyTrait<'h> for HeapObjectRead<'h, Instance> {
    instance_unary_slots! {
        py_abs_impl => "__abs__",
        py_invert_impl => "__invert__",
        py_floor_impl => "__floor__",
        py_ceil_impl => "__ceil__",
        py_trunc_impl => "__trunc__",
        py_neg_impl => "__neg__",
        py_pos_impl => "__pos__",
    }

    fn py_round_impl(&self, ndigits: Option<&Value>, vm: &mut VM<'h>) -> RunResult<Option<Value>> {
        if let Some(func) = class_member(self.get(vm.heap).class, "__round__", vm) {
            let args = ndigits.map_or(ArgValues::Empty, |n| ArgValues::One(n.clone_with_heap(vm.heap)));
            call_dunder_member(self.id(), func, args, vm).map(Some)
        } else {
            self.native_view(vm).py_round_impl(ndigits, vm)
        }
    }

    fn py_int_impl(&self, vm: &mut VM<'h>) -> RunResult<Option<Value>> {
        match call_int_dunder(self.id(), "__int__", vm)? {
            Some(value) => Ok(Some(value)),
            None => self.native_view(vm).py_int_impl(vm),
        }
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
            self.native_view(vm).py_float_impl(vm)
        }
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
        self.power_slot("__pow__", other, modulus, vm, |native, other, modulus, vm| {
            native.py_pow_impl(other, modulus, vm)
        })
    }

    fn py_rpow_impl(&self, other: &Value, modulus: Option<&Value>, vm: &mut VM<'h>) -> RunResult<Option<Value>> {
        self.power_slot("__rpow__", other, modulus, vm, |native, other, modulus, vm| {
            native.py_rpow_impl(other, modulus, vm)
        })
    }

    fn py_cmp_op(&self, other: &Value, op: CmpOperator, vm: &mut VM<'h>) -> RunResult<Option<bool>> {
        if self.get(vm.heap).native.is_phantom_object() {
            return Ok(None);
        }
        let name = match op {
            CmpOperator::Lt => "__lt__",
            CmpOperator::LtE => "__le__",
            CmpOperator::Gt => "__gt__",
            CmpOperator::GtE => "__ge__",
            _ => unreachable!("comparison slot requires an ordering operator"),
        };
        let result = call_dunder_args_sync(self.id(), name, ArgValues::One(other.clone_with_heap(vm.heap)), vm)?;
        if let Some(result) = result
            && !matches!(result, Value::NotImplemented)
        {
            defer_drop!(result, vm);
            Ok(Some(result.py_bool(vm)?))
        } else {
            Ok(None)
        }
    }

    fn py_len(&self, vm: &VM<'h>) -> RunResult<Option<usize>> {
        self.native_view(vm).py_len(vm)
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
        let instance = self.get(vm.heap);
        if instance.native_list(vm.heap).is_some() && !class_defines(instance.class, "__delitem__", vm) {
            return self.native_view(vm).py_delitem(key, vm);
        }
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
    /// Results use `py_bool`, whose handling of user objects is documented in
    /// `limitations/classes.md`.
    fn py_contains_impl(&self, item: &Value, vm: &mut VM<'h>) -> RunResult<Option<bool>> {
        let class_id = self.get(vm.heap).class();
        if matches!(class_dunder(class_id, "__contains__", vm), Some(Value::None)) {
            Err(ExcType::type_error_object_not_container(&class_name(
                class_id, vm.heap, vm.interns,
            )))
        } else {
            // The callee owns its argument, so the borrowed `item` is cloned;
            // `instance_call_dunder_sync` drops it again if there is no `__contains__`.
            let item = item.clone_with_heap(vm.heap);
            match instance_call_dunder_sync(self.id(), "__contains__", Some(item), vm)? {
                Some(result) => {
                    defer_drop!(result, vm);
                    Ok(Some(result.py_bool(vm)?))
                }
                None => Ok(None),
            }
        }
    }

    /// An integer subclass already has an index. Other instances can supply `__index__`.
    ///
    /// Validating the result here is both CPython's `__index__ returned non-int`
    /// check and what stops a class whose `__index__` returns another such
    /// instance from recursing — the caller converts a real int without
    /// re-entering the protocol.
    ///
    /// Runs synchronously like the other dunders here, so an `__index__` that
    /// calls an external/OS function raises rather than suspending.
    fn py_index_impl(&self, vm: &mut VM<'h>) -> RunResult<Option<Value>> {
        if let Some(n) = self.native_view(vm).py_index_impl(vm)? {
            Ok(Some(n))
        } else {
            call_int_dunder(self.id(), "__index__", vm)
        }
    }

    fn py_bool(&self, vm: &mut VM<'h>) -> RunResult<bool> {
        if let Some(result) = instance_call_dunder_sync(self.id(), "__bool__", None, vm)? {
            defer_drop!(result, vm);
            return match result {
                Value::Bool(b) => Ok(*b),
                _ => Err(ExcType::type_error(format!(
                    "__bool__ should return bool, returned {}",
                    result.py_type_name(vm)
                ))),
            };
        }
        if !self.get(vm.heap).native.is_phantom_object() && class_defines(self.get(vm.heap).class, "__len__", vm) {
            return Ok(native_subclass_len(self.id(), vm)? != 0);
        }
        self.native_view(vm).py_bool(vm)
    }

    fn py_type(&self, vm: &VM<'h>) -> TypeRef {
        TypeRef::Class(self.get(vm.heap).class)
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

    /// Returns `NotImplemented`; comparisons dispatch at the `Value` level because
    /// user and synthesized dataclass equality require the instance's `HeapId`.
    fn py_eq_impl(&self, _other: &Value, _vm: &mut VM<'h>) -> RunResult<Option<bool>> {
        Ok(None)
    }

    /// Hashes an instance, following CPython's precedence: the class's
    /// `__hash__` is used, `__hash__ = None` is the unhashable opt-out, and
    /// defining `__eq__` is the same opt-out implicitly. Otherwise, the instance
    /// inherits the native base hash. A `@dataclass`-generated `__hash__` runs natively.
    fn py_hash(&self, vm: &mut VM<'h>) -> RunResult<Option<HashValue>> {
        let class_id = self.get(vm.heap).class();
        if let Some(field_names) = dataclasses::generated_fields(class_id, "__hash__", vm) {
            dataclasses::dataclass_hash(self.id(), &field_names, vm).map(Some)
        } else if class_defines(class_id, "__hash__", vm) {
            if class_defines_not_none(class_id, "__hash__", vm) {
                instance_user_hash(self.id(), vm)
            } else {
                Ok(None)
            }
        } else if class_defines(class_id, "__eq__", vm) {
            // CPython's `type` sets `__hash__ = None` whenever `__eq__` is defined.
            Ok(None)
        } else {
            self.native_view(vm).py_hash(vm)
        }
    }

    /// Dispatches to the class's `__repr__` or inherits the native base representation.
    /// A `@dataclass`-generated `__repr__`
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
        // CPython also accepts a `__getitem__`-only class here; Monty has no
        // such fallback, so it reports not-iterable (see limitations/classes.md).
        let instance = self.get(vm.heap);
        match class_dunder(instance.class, "__iter__", vm) {
            Some(member) => !matches!(member, Value::None),
            None => instance.native.py_is_iterable(vm),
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
                Value::ModuleFunction(ModuleFunctions::Frozen(FrozenFunctions::GetIter)),
                Value::ModuleFunction(ModuleFunctions::Frozen(FrozenFunctions::ValidateIterator)),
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
                (
                    Value::Builtin(Builtins::Type(Type::from(e.exc_type()))),
                    Value::Ref(exc_id),
                )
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
        self.native.py_dec_ref_ids(stack);
        stack.push(self.class);
        self.attrs.py_dec_ref_ids(stack);
    }
}

/// Call the selected value, binding native methods without allocating a bound method.
fn instance_call_attr<'h>(id: HeapId, attr: &PyStr<'h>, args: ArgValues, vm: &mut VM<'h>) -> RunResult<CallResult> {
    let name = attr.as_str(vm);
    match descriptor::resolve_instance(id, name, vm) {
        descriptor::AttributeResolution::Getter(member) => {
            let member = member.clone_with_heap(vm.heap);
            defer_drop!(member, vm);
            descriptor::call_member(member, id, args, vm)
        }
        descriptor::AttributeResolution::Method(member, receiver) => {
            let member = member.clone_with_heap(vm.heap);
            defer_drop!(member, vm);
            vm.heap.inc_ref(receiver);
            vm.call_function(member, args.prepend(Value::Ref(receiver)))
        }
        resolution => {
            if let Some(callable) = resolution.into_value(vm) {
                defer_drop!(callable, vm);
                vm.call_function(callable, args)
            } else {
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
    match descriptor::resolve_instance(id, attr.as_str(vm), vm) {
        descriptor::AttributeResolution::Getter(member) => {
            let member = member.clone_with_heap(vm.heap);
            defer_drop!(member, vm);
            descriptor::get(member, Some(id), instance_class(id, vm), vm)
        }
        resolution => resolution.into_value(vm).map(CallResult::Value).ok_or_else(|| {
            ExcType::attribute_error(class_name(instance_class(id, vm), vm.heap, vm.interns), attr.as_str(vm))
        }),
    }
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
            descriptor::AttributeResolution::Getter(_) => FastAttributeLookupResult::Inconclusive,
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
        None => match vm.heap.get(self_id) {
            HeapData::Instance(instance) if let Some(text) = instance.native_str(vm.heap) => {
                Ok(text.clone_with_heap(vm.heap))
            }
            _ => instance_repr(self_id, vm),
        },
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
fn instance_call_str_dunder(self_id: HeapId, dunder: &'static str, vm: &mut VM<'_>) -> RunResult<Option<Value>> {
    // Only Python overrides start a new call. Native repr must share the caller's cycle guard.
    let Some(func) = class_member(instance_class(self_id, vm), dunder, vm) else {
        return Ok(None);
    };
    let result = call_dunder_member(self_id, func, ArgValues::Empty, vm)?;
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

/// Runs the Python length override or the inherited native descriptor and rejects negative lengths.
pub(crate) fn native_subclass_len(id: HeapId, vm: &mut VM<'_>) -> RunResult<i64> {
    let result = instance_call_dunder_sync(id, "__len__", None, vm)?
        .ok_or_else(|| ExcType::type_error_no_len(&class_name(instance_class(id, vm), vm.heap, vm.interns)))?;
    defer_drop!(result, vm);
    let len = result.as_int(vm)?;
    if len < 0 {
        Err(ExcType::value_error("__len__() should return >= 0"))
    } else {
        Ok(len)
    }
}

/// Validates integer conversion results, returning an exact int for bool and integer subclasses.
fn call_int_dunder(self_id: HeapId, dunder: &'static str, vm: &mut VM<'_>) -> RunResult<Option<Value>> {
    let Some(result) = instance_call_dunder_sync(self_id, dunder, None, vm)? else {
        return Ok(None);
    };
    defer_drop!(result, vm);
    result
        .as_py_int(vm)
        .map(|integer| Some(integer.to_value(vm.heap)))
        .ok_or_else(|| {
            ExcType::type_error_bad_dunder_return(
                class_name(instance_class(self_id, vm), vm.heap, vm.interns),
                dunder,
                "an int",
                result.py_type_name(vm),
            )
        })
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
    } else if let HeapData::Instance(instance) = vm.heap.get(self_id)
        && let TypeRef::Native(base @ (Type::List | Type::Str)) = instance.native_type(vm.heap)
        && let Ok(key) = dunder.parse()
        && let Some((_, AttrDef::Method(call))) = base.lookup_static_attr(key)
    {
        let attr = PyStr::Interned(vm.interns.intern_static(key));
        py_attrs::call_method(base, PyValue::from_heap(self_id, vm.heap), &attr, call, args, vm)?
            .require_synchronous(vm)
            .map(Some)
    } else {
        args.drop_with(vm);
        Ok(None)
    }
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
fn instance_class(self_id: HeapId, vm: &VM<'_>) -> HeapId {
    match vm.heap.get(self_id) {
        HeapData::Instance(inst) => inst.class,
        _ => unreachable!("instance_class called on non-instance heap value"),
    }
}

/// Dispatches the class's `__eq__`, falling back to the native implementation.
///
/// The user's value is preserved so direct equality can return it unchanged;
/// callers interpret `NotImplemented` according to their comparison mode. A
/// `@dataclass`-generated `__eq__` runs natively rather than through a call.
pub(crate) fn instance_user_eq(self_id: HeapId, other: &Value, vm: &mut VM<'_>) -> RunResult<Option<Value>> {
    let HeapData::Instance(instance) = vm.heap.get(self_id) else {
        return Ok(None);
    };
    let class_id = instance.class;
    if let Some(field_names) = dataclasses::generated_fields(class_id, "__eq__", vm) {
        let equal = dataclasses::dataclass_eq(self_id, &field_names, other, vm)?;
        Ok(Some(equal.map_or(Value::NotImplemented, Value::Bool)))
    } else if let Some(func) = class_member(class_id, "__eq__", vm) {
        let args = ArgValues::One(other.clone_with_heap(vm.heap));
        call_dunder_member(self_id, func, args, vm).map(Some)
    } else {
        let native = instance.native_view(self_id, vm);
        let rhs = other.numeric_backing(vm.heap);
        defer_drop!(rhs, vm);
        Ok(native.py_eq_impl(rhs.as_ref().unwrap_or(other), vm)?.map(Value::Bool))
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
    if let Some(integer) = result.as_py_int(vm) {
        integer.py_hash(vm)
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
fn call_member_bound(member: &Value, self_id: HeapId, args: ArgValues, vm: &mut VM<'_>) -> RunResult<CallResult> {
    descriptor::call_member(member, self_id, args, vm)
}

/// What a function found on an instance's class binds to: the instance, except
/// for the implicit staticmethod `__new__` (nothing) and the implicit
/// classmethod `__init_subclass__` (the class).
pub(super) fn implicit_receiver(attr: &str, self_id: HeapId, class_id: HeapId) -> Option<HeapId> {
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

        let class = HeapId::from_index(42);
        let bytes = minicbor_serde::to_vec(PlainInstance {
            class,
            attrs: Dict::new(),
            uuid: None,
        })
        .unwrap();
        let restored: Instance = minicbor_serde::from_slice(&bytes).unwrap();
        assert_eq!(restored.class(), class);
        assert!(restored.native.is_phantom_object());
        assert_eq!(
            minicbor_serde::to_vec(Instance::new(class, Dict::new())).unwrap(),
            bytes
        );
    }

    #[test]
    fn teardown_visits_each_owned_reference_once() {
        let class = HeapId::from_index(1);
        let backing = HeapId::from_index(2);
        let mut instance = Instance::with_native_value(class, Value::Ref(backing));
        let mut ids = Vec::new();
        instance.py_dec_ref_ids(&mut ids);
        assert_eq!(ids.len(), 2);
        assert!(ids.contains(&class));
        assert!(ids.contains(&backing));
    }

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
        state.clear_heap_values(&mut heap);
    }
}
