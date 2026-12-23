use std::{
    cell::{Cell, OnceCell},
    convert::Infallible,
    fmt::Write,
    iter::once,
    sync::atomic::{AtomicU64, Ordering},
};

use monty_types::MontyUuid;
use smallvec::smallvec;

use super::{
    BoundMethod, Dict, LazyHeapSet, OwnedTypeRef, PyTrait, Type, TypeRef, descriptor,
    instance::{class_dunder, class_member, is_method_value, namespace_member},
};
use crate::{
    annotations,
    args::ArgValues,
    boundary_uuid::create_uuid,
    builtins::{BuiltinsFunctions, type_},
    bytecode::{CallResult, RunReentryGuard, VM},
    defer_drop,
    dump_upgrade::names::StoredNames,
    exception_private::{ExcType, ExcTypeExt, RunError, RunResult},
    hash::{HashValue, identity_hash},
    heap::{
        BorrowedHeapReadMut, DropGuard, DropWithContext, Heap, HeapData, HeapId, HeapItem, HeapObjectRead, HeapReadMut,
        HeapReader, heap_read_ref_as_field_mut,
    },
    intern::{Interns, StaticStrings, StringId},
    py_attrs::NativeMethod,
    types::{Tuple, Union, str::PyStr, r#type::bind_init_subclass},
    value::{EitherStr, Value},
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
    /// Boundary identity, generated lazily the first time the class (or one of
    /// its instances) crosses to the host; dumped with the heap so it stays
    /// stable across restores.
    uuid: Option<MontyUuid>,
    /// No member needs descriptor-hook dispatch; native function binding is handled separately.
    /// Always false for a class with a user-defined base; [`Self::descriptor_hints`] covers those.
    /// Missing hints in older dumps default to false, retaining full precedence checks.
    #[serde(default)]
    descriptor_free: bool,
    /// Instance storage can be checked first, even with builtin non-data descriptors present.
    /// User-defined members remain candidates because their types can acquire setter/deleter hooks.
    #[serde(default)]
    data_descriptor_free: bool,
    /// Process-unique identity tag that keys the VM's `ClassLookupCache`, drawn on first use.
    /// Not dumped: a restored class draws a fresh tag.
    #[serde(skip)]
    version: OnceCell<u64>,
    /// Hints for this class's own namespace alone, scanned on first use and
    /// narrowed before each write. Not dumped: a restored class rescans.
    #[serde(skip)]
    own_hints: Cell<Option<DescriptorHints>>,
    /// Hints for the whole MRO and the namespace epoch they were derived at.
    #[serde(skip)]
    mro_hints: Cell<Option<(u64, DescriptorHints)>>,
}

/// Whether attribute access through a class can skip descriptor checks.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct DescriptorHints {
    /// No member needs descriptor-hook dispatch.
    pub descriptor_free: bool,
    /// No member can be a data descriptor.
    pub data_descriptor_free: bool,
}

impl DescriptorHints {
    /// Hints for a namespace holding only `value`.
    fn of(value: &Value, heap: &Heap) -> Self {
        Self {
            descriptor_free: !descriptor::may_be_descriptor(value, heap),
            data_descriptor_free: !descriptor::may_be_data_descriptor(value, heap),
        }
    }

    /// Hints holding for both namespaces.
    fn and(self, other: Self) -> Self {
        Self {
            descriptor_free: self.descriptor_free && other.descriptor_free,
            data_descriptor_free: self.data_descriptor_free && other.data_descriptor_free,
        }
    }
}

/// Hints for an empty namespace.
const NO_DESCRIPTORS: DescriptorHints = DescriptorHints {
    descriptor_free: true,
    data_descriptor_free: true,
};

/// Source of [`Class::version`] tags.
static NEXT_CLASS_VERSION: AtomicU64 = AtomicU64::new(1);

/// Draws a class tag no other class, past or present, has held.
///
/// Uniqueness lets the class lookup cache hold raw ids without refcounts: a freed
/// class's tag can never match a live one.
fn next_class_version() -> u64 {
    NEXT_CLASS_VERSION.fetch_add(1, Ordering::Relaxed)
}

/// Counts writes to any class namespace, invalidating every cached class lookup.
///
/// One global counter rather than a tag per class: a write to a base must
/// invalidate lookups cached on every subclass, and bases do not know their subclasses.
static NAMESPACE_EPOCH: AtomicU64 = AtomicU64::new(0);

/// The current [`NAMESPACE_EPOCH`]; a cached lookup is valid only while it is unchanged.
pub(crate) fn namespace_epoch() -> u64 {
    NAMESPACE_EPOCH.load(Ordering::Relaxed)
}

/// Invalidates cached class lookups after a class namespace write.
///
/// Runs after the write, since storing a key may run user `__eq__` code
/// that fills the cache from the old contents.
fn bump_namespace_epoch() {
    NAMESPACE_EPOCH.fetch_add(1, Ordering::Relaxed);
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
            uuid: None,
            descriptor_free,
            data_descriptor_free,
            version: OnceCell::new(),
            own_hints: Cell::new(None),
            mro_hints: Cell::new(None),
        }
    }

    /// This class's `ClassLookupCache` key.
    #[must_use]
    pub(crate) fn version(&self) -> u64 {
        *self.version.get_or_init(next_class_version)
    }

    /// Whether any member of this class or its ancestors can need descriptor dispatch.
    ///
    /// A class without a user-defined base keeps exact persisted hints. Otherwise a base
    /// can gain a descriptor after the subclass exists, so the hints are the conjunction of
    /// every class's own hints, rederived whenever any class namespace has been written.
    pub(crate) fn descriptor_hints(&self, heap: &Heap) -> DescriptorHints {
        if !self.mro.iter().any(|base| matches!(base, TypeRef::Class(_))) {
            return DescriptorHints {
                descriptor_free: self.descriptor_free,
                data_descriptor_free: self.data_descriptor_free,
            };
        }
        let epoch = namespace_epoch();
        if let Some((at, hints)) = self.mro_hints.get()
            && at == epoch
        {
            return hints;
        }
        let hints = self.mro.iter().fold(self.own_hints(heap), |hints, base| match base {
            TypeRef::Class(id) => match heap.get(*id) {
                HeapData::Class(base) => hints.and(base.own_hints(heap)),
                _ => hints,
            },
            TypeRef::Native(_) => hints,
        });
        self.mro_hints.set(Some((epoch, hints)));
        hints
    }

    /// Hints for this class's own namespace, scanning it on first use.
    fn own_hints(&self, heap: &Heap) -> DescriptorHints {
        self.own_hints.get().unwrap_or_else(|| {
            let hints = self.namespace.iter().fold(NO_DESCRIPTORS, |hints, (_, value)| {
                hints.and(DescriptorHints::of(value, heap))
            });
            self.own_hints.set(Some(hints));
            hints
        })
    }

    /// Narrows the hints before `value` is stored in this namespace.
    ///
    /// Scans first if needed, so a lookup that runs during the store cannot rescan the
    /// namespace without `value` and miss it. Replacing or removing a member never widens them.
    fn narrow_hints(&self, value: &Value, heap: &Heap) {
        let hints = self.own_hints(heap).and(DescriptorHints::of(value, heap));
        self.own_hints.set(Some(hints));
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

impl<'h> HeapReadMut<'h, Class> {
    /// Borrows the inline namespace for reader-gated attribute mutation.
    /// Every caller must call [`bump_namespace_epoch`] after writing.
    fn namespace_mut(&self) -> BorrowedHeapReadMut<'_, 'h, Dict> {
        heap_read_ref_as_field_mut!(self, Class, namespace)
    }

    /// Sets a class attribute (`Foo.x = 1`), returning the previous value (if any)
    /// for the caller to drop. Takes ownership of both `name` and `value`.
    ///
    /// Existing instances observe the change immediately: instance attribute reads
    /// fall through to this namespace.
    pub fn set_attr(&self, name: Value, value: Value, vm: &mut VM<'h>) -> RunResult<Option<Value>> {
        match name.as_str(vm) {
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
            _ => {
                // Clear hints before publishing a candidate, including instances whose types have no
                // hooks yet. Only writes that reach the namespace narrow them; rejected ones store nothing.
                // Re-enabling after replacement/deletion would require rescanning all remaining candidates.
                if descriptor::may_be_descriptor(&value, vm.heap) {
                    self.get_mut(vm.heap).descriptor_free = false;
                }
                if descriptor::may_be_data_descriptor(&value, vm.heap) {
                    self.get_mut(vm.heap).data_descriptor_free = false;
                }
                self.get(vm.heap).narrow_hints(&value, vm.heap);
                let result = self.namespace_mut().set(name, value, vm);
                bump_namespace_epoch();
                result
            }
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
        self.get(heap).narrow_hints(&value, heap);
        let previous = self.namespace_mut().set_interned_str(name, value, heap, interns);
        bump_namespace_epoch();
        previous
    }

    /// Removes a class attribute, returning it for the caller to drop.
    ///
    /// Only `@dataclass` needs this, to clear the `field()` object a class body
    /// bound for a factory-only field — CPython's decorator `delattr`s it.
    pub fn pop_attr(&self, name: &Value, vm: &mut VM<'h>) -> RunResult<Option<Value>> {
        let popped = self.namespace_mut().pop(name, vm);
        bump_namespace_epoch();
        Ok(popped?.map(|(key, value)| {
            key.drop_with(vm);
            value
        }))
    }
}

/// Look for a Python override before the native hook in the receiver's MRO.
pub(crate) fn lookup_type_hook<'a>(class: HeapId, name: &str, vm: &'a VM<'_>) -> RunResult<Option<&'a Value>> {
    for (index, ty) in TypeRef::Class(class).mro(vm.heap).enumerate() {
        vm.heap.tracker().check_time_every(index)?;
        match ty {
            TypeRef::Class(id) => {
                if let Some(member) = namespace_member(id, name, vm.heap, vm.interns) {
                    return Ok(Some(member));
                }
            }
            TypeRef::Native(Type::Type) => break,
            TypeRef::Native(_) => {}
        }
    }
    Ok(None)
}

impl<'h> HeapObjectRead<'h, Class> {
    /// The inherited `type.__call__` bypasses overrides on the metaclass.
    pub(crate) fn default_call(&self, args: ArgValues, vm: &mut VM<'h>) -> RunResult<CallResult> {
        if self.get(vm.heap).is_metaclass() {
            type_::call_type(self.id(), vm, args)
        } else {
            vm.instantiate_class(self.id(), args)
        }
    }
}

impl<'h> PyTrait<'h> for HeapObjectRead<'h, Class> {
    /// Calling an ordinary class `C` creates an instance of `C` by default.
    /// Calling a metaclass `M` as `M(name, bases, namespace)` creates a class object.
    /// That class is an instance of the selected metaclass, which can be a subclass of `M`.
    fn py_call(&mut self, args: ArgValues, vm: &mut VM<'h>) -> RunResult<CallResult> {
        let TypeRef::Class(meta) = self.get(vm.heap).metaclass() else {
            return self.default_call(args, vm);
        };
        let mut pending = DropGuard::new(args, vm);
        let (_, vm) = pending.as_parts_mut();
        let member = lookup_type_hook(meta, "__call__", vm)?.map(|value| value.clone_with_heap(vm.heap));
        let (args, vm) = pending.into_parts();
        let Some(member) = member else {
            return self.default_call(args, vm);
        };
        defer_drop!(member, vm);
        // A callable stored as __call__ can re-enter native dispatch without pushing a frame.
        if let Err(error) = vm.enter_run_reentry() {
            args.drop_with(vm);
            return Err(error.into());
        }
        descriptor::call_member(member, self.id(), args, &mut RunReentryGuard::new(vm))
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
                Ok(hook) => hook,
                Err(error) => {
                    if matches!(&error, RunError::Exc(raise) if Type::from(raise.exc.exc_type()).is_subclass_of(Type::AttributeError))
                    {
                        error.drop_with(vm);
                        None
                    } else {
                        return Err(error);
                    }
                }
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
        let name = attr.static_string(vm);
        if matches!(name, Some(StaticStrings::DunderCall | StaticStrings::DunderPrepare))
            || (name == Some(StaticStrings::DunderNew) && self.get(vm.heap).is_metaclass())
        {
            let (args, vm) = guard.into_parts();
            return descriptor::call_attr(self.clone_value(vm.heap), attr, args, vm);
        }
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
        "__call__" => return class_type_hook(class_id, StaticStrings::DunderCall, vm).map(Some),
        "__new__" if class.is_metaclass() => return class_type_hook(class_id, StaticStrings::DunderNew, vm).map(Some),
        "__prepare__" => return class_type_hook(class_id, StaticStrings::DunderPrepare, vm).map(Some),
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

/// Explicit hook lookup honors data descriptors on the metaclass before members of the class.
fn class_type_hook(class_id: HeapId, hook: StaticStrings, vm: &mut VM<'_>) -> RunResult<CallResult> {
    let HeapData::Class(class) = vm.heap.get(class_id) else {
        unreachable!()
    };
    let meta_member = match class.metaclass() {
        TypeRef::Class(id) => lookup_type_hook(id, hook.into(), vm)?.map(|member| (member, Some(class_id), id)),
        TypeRef::Native(_) => None,
    };
    let unbound = class.is_metaclass();
    let selected = if meta_member
        .is_some_and(|(member, _, _)| descriptor::has_get(member, vm) && descriptor::is_data(member, vm))
    {
        meta_member
    } else if let Some(member) = lookup_type_hook(class_id, hook.into(), vm)? {
        Some((member, None, class_id))
    } else if unbound {
        None
    } else {
        meta_member
    };
    if let Some((member, instance, owner)) = selected {
        let member = member.clone_with_heap(vm.heap);
        defer_drop!(member, vm);
        return descriptor::get(member, instance, owner, vm);
    }
    if hook == StaticStrings::DunderNew {
        return Ok(CallResult::Value(NativeMethod::static_method(Type::Type, hook, vm)));
    }
    let receiver = if hook == StaticStrings::DunderPrepare {
        let owner = if unbound {
            TypeRef::Class(class_id)
        } else {
            class.metaclass()
        };
        Some(owner.to_value(vm.heap))
    } else {
        (!unbound).then(|| TypeRef::Class(class_id).to_value(vm.heap))
    };
    Ok(CallResult::Value(NativeMethod::descriptor(
        Type::Type,
        hook,
        receiver,
        vm,
    )))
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
