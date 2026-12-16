use std::{
    cell::{Cell, OnceCell},
    convert::Infallible,
    fmt::Write,
    iter::once,
    ptr,
};

use monty_types::MontyUuid;
use smallvec::smallvec;

use super::{
    BoundMethod, Dict, LazyHeapSet, OwnedTypeRef, PyTrait, Type, TypeRef, descriptor,
    instance::{class_dunder, class_member, is_method_value},
};
use crate::{
    annotations,
    args::ArgValues,
    boundary_uuid::create_uuid,
    builtins::{Builtins, BuiltinsFunctions, type_},
    bytecode::{CallResult, VM},
    defer_drop,
    dump_upgrade::names::StoredNames,
    exception_private::{ExcType, ExcTypeExt, RunError, RunResult},
    hash::{HashValue, identity_hash},
    heap::{
        BorrowedHeapReadMut, DropGuard, DropWithContext, Heap, HeapData, HeapId, HeapItem, HeapObjectRead, HeapPayload,
        HeapReadMut, HeapReader, heap_read_ref_as_field_mut,
    },
    intern::{Interns, StaticStrings, StringId},
    types::{Tuple, Union, str::PyStr, r#type::bind_init_subclass},
    value::{EitherStr, VALUE_SIZE, Value},
};

/// A user-defined class object created by a `class Foo: ...` statement.
///
/// Holds the class name and a `namespace` [`Dict`] mapping member names to values:
/// methods (stored as `DefFunction`/`Closure` values) and class variables. The
/// class's own [`HeapId`] is its type identity — `type(x) is Foo` and `isinstance`
/// work via reference identity, so there is no separate type-id counter.
///
/// Attribute lookup follows the stored C3 method resolution order.
#[derive(Debug, serde::Serialize, serde::Deserialize)]
pub(crate) struct Class {
    /// Owned name identity for `repr` and `__name__`: interned for compiled
    /// `class` statements, or a retained string from `type(name, bases, dict)`.
    name: EitherStr,
    /// Members: method name / class-variable name -> value.
    namespace: Dict,
    /// An owned reference to the Python metaclass. `None` denotes native `type`, including in older dumps.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    metaclass: Option<HeapId>,
    /// Direct bases in declaration order (`__bases__`), owning their class
    /// references. Empty for a class written before inheritance, read as `(object,)`.
    #[serde(default)]
    bases: Box<[OwnedTypeRef]>,
    /// The C3 linearisation after this class (`__mro__[1:]`), ending at `object`.
    /// Borrowed: each base owns its own ancestors and `__bases__` never changes.
    #[serde(default)]
    mro: Box<[TypeRef]>,
    /// Whether this class inherits from `type`, derived from its immutable `mro`.
    /// Recomputed on first use after restoring a dump.
    #[serde(skip)]
    is_metaclass: OnceCell<bool>,
    /// CPython's allocation slot. A native `__new__` preserves the previous slot,
    /// so the namespace alone cannot reconstruct it after reassignment.
    #[serde(default)]
    python_new: Cell<Option<bool>>,
    /// A class decorator usually changes `__new__` before any subclasses exist.
    /// After restore, conservatively check for descendants on the next change.
    #[serde(skip)]
    known_leaf: Cell<bool>,
    /// Boundary identity, generated lazily the first time the class (or one of
    /// its instances) crosses to the host; dumped with the heap so it stays
    /// stable across restores.
    uuid: Option<MontyUuid>,
    /// No member needs descriptor-hook dispatch; native function binding is handled separately.
    /// Missing hints in older dumps default to false, retaining full precedence checks.
    #[serde(default)]
    descriptor_free: bool,
    /// Instance storage can be checked first, even with builtin non-data descriptors present.
    /// User-defined members remain candidates because their types can acquire setter/deleter hooks.
    #[serde(default)]
    data_descriptor_free: bool,
}

/// Only bare native constructor wrappers preserve the existing slot.
/// A staticmethod wrapping one still installs Python dispatch.
fn native_new(value: &Value, vm: &VM<'_>) -> bool {
    match value {
        Value::Builtin(Builtins::Function(BuiltinsFunctions::ObjectNew)) => true,
        Value::NativeMethod(method) => method.is_new(vm),
        _ => false,
    }
}

impl Class {
    /// Creates a new class object with no explicit bases, so `object` is its only ancestor.
    #[must_use]
    pub fn new(name: EitherStr, namespace: Dict, heap: &Heap) -> Self {
        Self::with_bases(name, namespace, None, Box::default(), Box::default(), heap)
    }

    /// Creates a class with `bases` (whose class references it takes) and the
    /// C3 linearisation `mro` of those bases, which must end at `object`.
    #[must_use]
    pub(crate) fn with_bases(
        name: EitherStr,
        namespace: Dict,
        metaclass: Option<HeapId>,
        bases: Box<[OwnedTypeRef]>,
        mro: Box<[TypeRef]>,
        heap: &Heap,
    ) -> Self {
        for base in &bases {
            if let Some(id) = base.class_id()
                && let HeapData::Class(parent) = heap.get(id)
            {
                parent.known_leaf.set(false);
            }
        }
        // A base can acquire a descriptor after the subclass is created.
        let local_only = !mro.iter().any(|base| matches!(base, TypeRef::Class(_)));
        let descriptor_free = local_only
            && namespace
                .iter()
                .all(|(_, value)| !descriptor::may_be_descriptor(value, heap));
        let data_descriptor_free = local_only
            && namespace
                .iter()
                .all(|(_, value)| !descriptor::may_be_data_descriptor(value, heap));
        Self {
            name,
            namespace,
            metaclass,
            bases,
            is_metaclass: OnceCell::from(mro.contains(&TypeRef::Native(Type::Type))),
            mro,
            python_new: Cell::new(None),
            known_leaf: Cell::new(true),
            uuid: None,
            descriptor_free,
            data_descriptor_free,
        }
    }

    /// No stored member can require descriptor-hook dispatch without a namespace write.
    pub(crate) fn descriptor_free(&self) -> bool {
        self.descriptor_free
    }

    /// No stored member can become a data descriptor without a namespace write.
    pub(crate) fn data_descriptor_free(&self) -> bool {
        self.data_descriptor_free
    }

    /// Boundary identity of the class, generated and stored on first use so
    /// repeated crossings (and dump/restore) observe the same id. Only
    /// `HeapReader::boundary_uuid` may call this: it also indexes the new id.
    pub(crate) fn boundary_uuid(&mut self) -> MontyUuid {
        *self.uuid.get_or_insert_with(create_uuid)
    }

    /// The boundary identity, if the class (or an instance) has crossed to the host.
    #[must_use]
    pub fn uuid(&self) -> Option<MontyUuid> {
        self.uuid
    }

    /// Returns the class name (interned or heap-owned).
    #[must_use]
    pub fn name(&self) -> &EitherStr {
        &self.name
    }

    /// Returns a reference to the class member namespace.
    #[must_use]
    pub fn namespace(&self) -> &Dict {
        &self.namespace
    }

    pub(crate) fn metaclass(&self) -> TypeRef {
        self.metaclass.map_or(TypeRef::Native(Type::Type), TypeRef::Class)
    }

    /// Whether instances of this class need class-object storage.
    pub(crate) fn is_metaclass(&self) -> bool {
        *self
            .is_metaclass
            .get_or_init(|| self.mro.contains(&TypeRef::Native(Type::Type)))
    }

    /// New classes inherit the primary base's slot unless a Python allocator is visible.
    /// Walk bases iteratively when restoring older dumps without slots.
    pub(crate) fn uses_python_new(&self, vm: &VM<'_>) -> RunResult<bool> {
        if let Some(cached) = self.python_new.get() {
            return Ok(cached);
        }
        let mut class = self;
        let tracker = vm.heap.tracker();
        let mut visited = 0;
        let mut poll = || {
            let index = visited;
            visited += 1;
            tracker.check_time_every(index)
        };
        let dispatch = loop {
            poll()?;
            let member = class.try_lookup("__new__", vm.heap, vm.interns, |_| poll())?;
            if member.is_some_and(|value| !native_new(value, vm)) {
                break true;
            }
            let Some(base) = class.bases.first().and_then(|base| base.class_id()) else {
                break false;
            };
            class = Self::from_heap_data(vm.heap.get(base)).expect("Python base class");
            if let Some(cached) = class.python_new.get() {
                break cached;
            }
        };
        self.python_new.set(Some(dispatch));
        Ok(dispatch)
    }

    /// A Python member selects dynamic dispatch. A native wrapper, including
    /// `object.__new__` after deletion, leaves the current slot alone.
    fn update_new_slot(&self, vm: &VM<'_>) -> RunResult<()> {
        if self.python_new.get() == Some(false) {
            let member = self.try_lookup("__new__", vm.heap, vm.interns, |i| {
                vm.heap.tracker().check_time_every(i)
            })?;
            if member.is_some_and(|value| !native_new(value, vm)) {
                self.python_new.set(Some(true));
            }
        }
        Ok(())
    }

    /// The direct bases (`__bases__`); empty means `(object,)`.
    #[must_use]
    pub(crate) fn bases(&self) -> &[OwnedTypeRef] {
        &self.bases
    }

    /// Looks `name` up in this class's namespace, then in each ancestor class's
    /// in MRO order. Native ancestors carry no namespace, so they are skipped.
    #[must_use]
    pub(crate) fn lookup<'h>(&'h self, name: &str, heap: &'h Heap, interns: &Interns) -> Option<&'h Value> {
        self.try_lookup(name, heap, interns, |_| Ok(()))
            .unwrap_or_else(|never: Infallible| match never {})
    }

    /// Select the same member for attribute reads and direct calls. A metaclass
    /// member binds to the class as its instance, so return its owner too.
    fn lookup_attr<'a>(&'a self, name: &str, vm: &'a VM<'_>) -> Option<(&'a Value, Option<HeapId>)> {
        let member = self.lookup(name, vm.heap, vm.interns);
        if name == "__class_getitem__"
            && let Some(meta) = self.metaclass
            && let Some(hook) = class_dunder(meta, name, vm)
            && (member.is_none() || (descriptor::has_get(hook, vm) && descriptor::is_data(hook, vm)))
        {
            return Some((hook, Some(meta)));
        }
        member.map(|value| (value, None))
    }

    /// Looks up `name` in MRO order and calls `poll` before visiting each ancestor.
    pub(crate) fn try_lookup<'h, E>(
        &'h self,
        name: &str,
        heap: &'h Heap,
        interns: &Interns,
        mut poll: impl FnMut(usize) -> Result<(), E>,
    ) -> Result<Option<&'h Value>, E> {
        if let Some(value) = self.namespace.get_by_str(name, heap, interns) {
            return Ok(Some(value));
        }
        for (index, ancestor) in self.mro.iter().enumerate() {
            poll(index)?;
            if let TypeRef::Class(id) = ancestor
                && let HeapData::Class(class) = heap.get(*id)
                && let Some(value) = class.namespace.get_by_str(name, heap, interns)
            {
                return Ok(Some(value));
            }
        }
        Ok(None)
    }

    /// The ancestors after this class in method resolution order, ending at `object`.
    #[must_use]
    pub(crate) fn ancestors(&self) -> &[TypeRef] {
        /// The MRO tail of a class with no explicit bases.
        const OBJECT_ONLY: &[TypeRef] = &[TypeRef::Native(Type::Object)];
        if self.mro.is_empty() { OBJECT_ONLY } else { &self.mro }
    }
}

/// Whether construction calls the most derived class's `__new__` member.
pub(crate) fn uses_python_new(class_id: HeapId, vm: &VM<'_>) -> RunResult<bool> {
    Class::from_heap_data(vm.heap.get(class_id))
        .expect("Python class")
        .uses_python_new(vm)
}

/// Explicitly assigning `object.__init__` restores the default initializer.
pub(crate) fn init_override<'v>(class_id: HeapId, vm: &'v VM<'_>) -> Option<&'v Value> {
    super::instance::class_lookup(class_id, "__init__", vm.heap, vm.interns)
        .filter(|value| !matches!(value, Value::Builtin(Builtins::Function(BuiltinsFunctions::ObjectInit))))
}

impl<'h> HeapReadMut<'h, Class> {
    /// Borrows the inline namespace for reader-gated attribute mutation.
    fn namespace_mut(&self) -> BorrowedHeapReadMut<'_, 'h, Dict> {
        heap_read_ref_as_field_mut!(self, Class, namespace)
    }

    /// Sets a class attribute (`Foo.x = 1`), returning the previous value (if any)
    /// for the caller to drop. Takes ownership of both `name` and `value`.
    ///
    /// Existing instances observe the change immediately: instance attribute reads
    /// fall through to this namespace.
    pub fn set_attr(&self, name: Value, value: Value, vm: &mut VM<'h>) -> RunResult<Option<Value>> {
        // Clear hints before publishing a candidate, including instances whose types have no hooks yet.
        // Re-enabling after replacement/deletion would require rescanning all remaining candidates.
        if descriptor::may_be_descriptor(&value, vm.heap) {
            self.get_mut(vm.heap).descriptor_free = false;
        }
        if descriptor::may_be_data_descriptor(&value, vm.heap) {
            self.get_mut(vm.heap).data_descriptor_free = false;
        }
        match name.as_str(vm) {
            Some("__new__") => self.change_new(Some((name, value)), vm),
            Some("__bases__" | "__class__") => {
                [name, value].drop_with(vm);
                Err(ExcType::type_error("type controls __class__ and __bases__"))
            }
            Some("__mro__") => {
                [name, value].drop_with(vm);
                Err(ExcType::attribute_error_not_writable("__mro__", "type"))
            }
            Some("__qualname__") if !value.is_str(vm.heap) => {
                let class_name = self.get(vm.heap).name.as_str(vm.heap, vm.interns).to_owned();
                let value_type = value.py_type_name(vm).into_owned();
                [name, value].drop_with(vm);
                Err(ExcType::type_error(format!(
                    "can only assign string to {class_name}.__qualname__, not '{value_type}'"
                )))
            }
            _ => self.namespace_mut().set(name, value, vm),
        }
    }

    /// [`set_attr`](Self::set_attr) for a dump upgrade, which has no VM and
    /// cannot fail: see `HeapRead::<Dict>::set_interned_str`.
    pub(crate) fn set_interned_attr(
        &self,
        name: StringId,
        value: Value,
        heap: &mut HeapReader<'h>,
        interns: &Interns,
    ) -> Option<Value> {
        // Dump upgrades currently write native methods; keep other future writers conservative too.
        if descriptor::may_be_descriptor(&value, heap) {
            self.get_mut(heap).descriptor_free = false;
        }
        if descriptor::may_be_data_descriptor(&value, heap) {
            self.get_mut(heap).data_descriptor_free = false;
        }
        self.namespace_mut().set_interned_str(name, value, heap, interns)
    }

    /// Removes a class attribute, returning it for the caller to drop.
    ///
    /// Used by `delattr` and by the dataclass decorator for factory-only fields.
    pub fn pop_attr(&self, name: &Value, vm: &mut VM<'h>) -> RunResult<Option<Value>> {
        if name.as_str(vm) == Some("__new__") {
            self.change_new(None, vm)
        } else {
            self.remove_member(name, vm)
        }
    }

    /// Preserve the old slot before changing the MRO lookup result, including for
    /// classes restored from dumps that predate allocation slots.
    fn change_new(&self, replacement: Option<(Value, Value)>, vm: &mut VM<'h>) -> RunResult<Option<Value>> {
        let mut pending = DropGuard::new(replacement, vm);
        let vm = pending.ctx();
        let class = self.get(vm.heap);
        class.uses_python_new(vm)?;
        let classes = if class.known_leaf.get() {
            Vec::new()
        } else {
            self.object_allocators(vm)?
        };
        let (replacement, vm) = pending.into_parts();
        defer_drop!(classes, vm);
        let previous = if let Some((name, value)) = replacement {
            self.namespace_mut().set(name, value, vm)?
        } else {
            self.remove_member(
                &Value::InternString(vm.interns.intern_static(StaticStrings::DunderNew)),
                vm,
            )?
        };
        let mut previous = DropGuard::new(previous, vm);
        let vm = previous.ctx();
        self.get(vm.heap).update_new_slot(vm)?;
        for (i, value) in classes.iter().enumerate() {
            vm.heap.tracker().check_time_every(i)?;
            value
                .get_as::<Class>(vm.heap)
                .expect("held class")
                .update_new_slot(vm)?;
        }
        Ok(previous.into_inner())
    }

    /// Monty has no subclass registry. Scan live classes only on `__new__` writes,
    /// retaining descendants that can still switch to Python dispatch.
    fn object_allocators(&self, vm: &mut VM<'h>) -> RunResult<Vec<Value>> {
        let mut classes = DropGuard::new(Vec::new(), vm);
        let (values, vm) = classes.as_parts_mut();
        let target = self.get(vm.heap);
        let tracker = vm.heap.tracker();
        for index in 0..vm.heap.size() {
            tracker.check_time_every(index)?;
            let id = HeapId::from_index(index);
            let slot = vm.heap.read_ptr(id);
            if slot.try_entry(vm.heap).is_none() {
                continue;
            }
            let HeapData::Class(class) = slot.data(vm.heap) else {
                continue;
            };
            if class.python_new.get() == Some(true) {
                continue;
            }
            let mut affected = false;
            for (i, ancestor) in class.ancestors().iter().enumerate() {
                tracker.check_time_every(i)?;
                if let TypeRef::Class(base) = ancestor
                    && matches!(vm.heap.get(*base), HeapData::Class(parent) if ptr::eq(target, parent.as_ref()))
                {
                    affected = true;
                    break;
                }
            }
            if affected && !class.uses_python_new(vm)? {
                tracker.check_growth(values.len(), values.capacity(), VALUE_SIZE)?;
                vm.heap.inc_ref(id);
                values.push(Value::Ref(id));
            }
        }
        Ok(classes.into_inner())
    }

    /// Remove a namespace entry and release its key.
    fn remove_member(&self, name: &Value, vm: &mut VM<'h>) -> RunResult<Option<Value>> {
        Ok(self.namespace_mut().pop(name, vm)?.map(|(key, value)| {
            key.drop_with(vm);
            value
        }))
    }
}

impl<'h> PyTrait<'h> for HeapObjectRead<'h, Class> {
    /// Calling an ordinary class `C` creates an instance of `C` by default.
    /// Calling a metaclass `M` as `M(name, bases, namespace)` creates a class object.
    /// That class is an instance of the selected metaclass, which can be a subclass of `M`.
    fn py_call(&mut self, args: ArgValues, vm: &mut VM<'h>) -> RunResult<CallResult> {
        let class = self.get(vm.heap);
        // `C(...)` looks up `__call__` on `type(C)`. When `type(C) is M`, this
        // checks `M` for an override. Monty implements the inherited
        // `type.__call__` here and raises `NotImplementedError` for overrides.
        if let TypeRef::Class(metaclass_id) = class.metaclass()
            && let Err(error) = type_::reject_metaclass_hooks(metaclass_id, &["__call__"], vm)
        {
            args.drop_with(vm);
            return Err(error);
        }

        // A subclass of `type` allocates a `Class` with its own namespace and
        // bases. All three positional arguments are required. The supplied
        // namespace means a direct call skips the `__prepare__` step.
        if class.is_metaclass() {
            // Allocation and MRO calculation use the native implementation.
            // Overrides of `__new__`, `__init__`, or `mro` on the selected
            // metaclass raise `NotImplementedError`.
            return type_::call_type(TypeRef::Class(self.id()), vm, args);
        }

        // Ordinary classes support a custom `__new__`. The VM runs `__init__`
        // on a result with ordinary instance storage whose class is `C` or a
        // subclass of `C`.
        vm.instantiate_class(self.id(), args)
    }

    fn py_type(&self, vm: &VM<'h>) -> TypeRef {
        self.get(vm.heap).metaclass()
    }

    fn py_or_impl(&self, other: &Value, vm: &mut VM<'h>) -> RunResult<Option<Value>> {
        Union::heap_or(self, other, vm)
    }

    fn py_ror_impl(&self, other: &Value, vm: &mut VM<'h>) -> RunResult<Option<Value>> {
        Union::heap_ror(self, other, vm)
    }

    /// A metaclass subscription slot takes precedence over the class hook.
    fn py_getitem(&self, key: &Value, vm: &mut VM<'h>) -> RunResult<Value> {
        let callable = if let Some(meta) = self.get(vm.heap).metaclass
            && let Some(slot) = class_member(meta, "__getitem__", vm)
        {
            defer_drop!(slot, vm);
            descriptor::get(slot, Some(self.id()), meta, vm)?.require_synchronous(vm)?
        } else {
            // An absent hook or an explicit None disables subscription. Only
            // AttributeError during lookup counts as absence, never one from the call.
            let attr = PyStr::Interned(vm.interns.intern_static(StaticStrings::ClassGetitem));
            let lookup = class_getattr(self.id(), &attr, vm)
                .and_then(|result| result.map(|call| call.require_synchronous(vm)).transpose());
            let hook = match lookup {
                Err(RunError::Exc(raise)) if Type::from(raise.exc.exc_type()).is_subclass_of(Type::AttributeError) => {
                    None
                }
                result => result?,
            };
            hook.filter(|value| !matches!(value, Value::None)).ok_or_else(|| {
                ExcType::type_error_type_not_subscriptable(self.get(vm.heap).name.as_str(vm.heap, vm.interns))
            })?
        };
        defer_drop!(callable, vm);
        let args = ArgValues::One(key.clone_with_heap(vm.heap));
        vm.call_function(callable, args)?.require_synchronous(vm)
    }

    fn py_set_attr(&mut self, name: &PyStr<'h>, value: Value, vm: &mut VM<'h>) -> RunResult<()> {
        if name.as_str(vm) == "__annotations__" {
            return annotations::set_class_annotations(self.id(), value, vm);
        }
        let mut value_guard = DropGuard::new(value, vm);
        let name = name.clone_value(value_guard.ctx().heap);
        let (value, vm) = value_guard.into_parts();
        let old_value = self.set_attr(name, value, vm)?;
        old_value.drop_with(vm);
        Ok(())
    }

    fn py_eq_impl(&self, _other: &Value, _vm: &mut VM<'h>) -> RunResult<Option<bool>> {
        // Classes return `NotImplemented`; rich equality's final identity
        // fallback makes a class equal only to itself.
        Ok(None)
    }

    fn py_hash(&self, _vm: &mut VM<'h>) -> RunResult<Option<HashValue>> {
        // Class objects hash by identity (like CPython type objects).
        Ok(Some(identity_hash(self.id())))
    }

    fn py_repr_fmt(&self, f: &mut impl Write, vm: &mut VM<'h>, _heap_ids: &mut LazyHeapSet) -> RunResult<()> {
        Ok(write!(
            f,
            "<class '{}'>",
            self.get(vm.heap).name.as_str(vm.heap, vm.interns)
        )?)
    }

    fn py_getattr(&self, attr: &PyStr<'h>, vm: &mut VM<'h>) -> RunResult<Option<CallResult>> {
        // PEP 649: computed from the class's own `__annotate__` on first access,
        // which may run Python code, so it cannot go through `class_getattr`.
        if attr.as_str(vm) == "__annotations__" {
            return annotations::class_annotations(self.id(), vm).map(Some);
        }
        match class_getattr(self.id(), attr, vm)? {
            Some(call) => Ok(Some(call)),
            None => Err(ExcType::attribute_error_type(
                self.get(vm.heap).name.as_str(vm.heap, vm.interns),
                attr.as_str(vm),
            )),
        }
    }

    /// `Foo.method(args)` calls the raw member with the given args: no `self`
    /// is inserted, the caller passes the instance explicitly. `__init_subclass__`
    /// is an implicit classmethod, which `class_getattr` binds to the class.
    fn py_call_attr(&mut self, vm: &mut VM<'h>, attr: &PyStr<'h>, args: ArgValues) -> RunResult<CallResult> {
        let mut guard = DropGuard::new(args, vm);
        let (_, vm) = guard.as_parts_mut();
        // Synthesized metaclass attributes must follow the same read path as LoadAttr.
        if !matches!(
            attr.as_str(vm),
            "__name__"
                | "__qualname__"
                | "__module__"
                | "__bases__"
                | "__mro__"
                | "__annotate__"
                | "__annotate_func__"
                | "__annotations__"
        ) && let Some((member, _)) = self.get(vm.heap).lookup_attr(attr.as_str(vm), vm)
            && descriptor::has_get(member, vm)
        {
            let (args, vm) = guard.into_parts();
            vm.heap.inc_ref(self.id());
            descriptor::call_attr(Value::Ref(self.id()), attr, args, vm)
        } else {
            let result = self
                .py_getattr(attr, vm)?
                .expect("class read returns a result or raises");
            let callable = result.require_synchronous(vm)?;
            let (args, vm) = guard.into_parts();
            defer_drop!(callable, vm);
            vm.call_function(callable, args)
        }
    }
}

/// Reads an attribute of the class `class_id`, `None` when it has no such member.
///
/// Follows CPython's `type_getattro`: the metatype's data descriptors
/// (`__name__`, `__bases__`, `__mro__`) shadow the class's
/// own members, which come next in MRO order, then the members native
/// ancestors provide (`object.__init__`), then `type`'s methods (`mro`).
pub(crate) fn class_getattr<'h>(class_id: HeapId, attr: &PyStr<'h>, vm: &mut VM<'h>) -> RunResult<Option<CallResult>> {
    let HeapData::Class(class) = vm.heap.get(class_id) else {
        unreachable!("class_getattr takes a class")
    };
    let attr_str = attr.as_str(vm);
    let is_init_subclass = attr_str == "__init_subclass__";
    Ok(Some(CallResult::Value(match attr_str {
        "__class__" => class.metaclass().to_value(vm.heap),
        "__name__" => class.name.clone_with_heap(vm.heap).into_value(),
        "__qualname__" => class
            .namespace
            .get_by_str("__qualname__", vm.heap, vm.interns)
            .map_or_else(
                || class.name.clone_with_heap(vm.heap).into_value(),
                |value| value.clone_with_heap(vm.heap),
            ),
        "__module__" => {
            if let Some(member) = class.namespace.get_by_str("__module__", vm.heap, vm.interns) {
                let member = member.clone_with_heap(vm.heap);
                if descriptor::has_get(&member, vm) {
                    defer_drop!(member, vm);
                    return descriptor::get(member, None, class_id, vm).map(Some);
                }
                member
            } else {
                Value::InternString(vm.interns.intern_static(StaticStrings::DunderMain))
            }
        }
        "__bases__" => bases_tuple(class, vm.heap),
        "__mro__" => mro_tuple(class_id, vm.heap),
        // Annotations are per class: an inherited `__annotate__` would describe the base.
        "__annotate__" | "__annotate_func__" => class
            .namespace
            .get_by_str(attr_str, vm.heap, vm.interns)
            .map_or(Value::None, |value| value.clone_with_heap(vm.heap)),
        _ => {
            if let Some((member, meta)) = class.lookup_attr(attr_str, vm) {
                let member = member.clone_with_heap(vm.heap);
                if meta.is_some() || descriptor::has_get(&member, vm) {
                    defer_drop!(member, vm);
                    let instance = meta.map(|_| class_id);
                    return descriptor::get(member, instance, meta.unwrap_or(class_id), vm).map(Some);
                }
                if attr_str == "__init_subclass__" && is_method_value(&member, vm) {
                    vm.heap.inc_ref(class_id);
                    bind_init_subclass(Value::Ref(class_id), member, vm.heap)
                } else {
                    member
                }
            } else if let Some(native) = class.ancestors().iter().find_map(|ancestor| ancestor.native())
                && let Some(member) = native.class_constant(attr, vm)
            {
                if is_init_subclass {
                    vm.heap.inc_ref(class_id);
                    bind_init_subclass(Value::Ref(class_id), member, vm.heap)
                } else {
                    member
                }
            } else if attr.as_str(vm) == "mro" {
                vm.heap.inc_ref(class_id);
                BoundMethod::allocate(Value::Ref(class_id), Value::from(BuiltinsFunctions::TypeMro), vm.heap)
            } else {
                return Ok(None);
            }
        }
    })))
}

/// `cls.__bases__`: the declared bases, or `(object,)` for a class with none.
fn bases_tuple(class: &Class, heap: &Heap) -> Value {
    let items = if class.bases.is_empty() {
        smallvec![Value::from(Type::Object)]
    } else {
        class.bases.iter().map(|base| base.borrow().to_value(heap)).collect()
    };
    Tuple::allocate(items, heap)
}

/// `cls.__mro__`: the class itself followed by its ancestors.
pub(crate) fn mro_tuple(class_id: HeapId, heap: &Heap) -> Value {
    let items = TypeRef::Class(class_id).mro(heap).map(|ty| ty.to_value(heap)).collect();
    Tuple::allocate(items, heap)
}

impl StoredNames for Class {
    fn names_mut(&mut self) -> impl Iterator<Item = &mut EitherStr> {
        once(&mut self.name)
    }
}

impl HeapItem for Class {
    fn py_dec_ref_ids(&mut self, stack: &mut Vec<HeapId>) {
        self.name.py_dec_ref_ids(stack);
        stack.extend(self.metaclass.take());
        stack.extend(self.bases.iter().filter_map(|base| base.class_id()));
        self.namespace.py_dec_ref_ids(stack);
    }
}

#[cfg(test)]
#[path = "../../tests/unit/class.rs"]
mod tests;
