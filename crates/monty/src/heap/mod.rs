//! Python's instantiation of the [`monty_heap`] arena.
//!
//! [`HeapData`] is the payload; this module adds the typed read handles (newtypes over
//! `monty_heap`'s, so Python types can give them inherent methods), the payload
//! registry, and the weak indexes and singletons kept beside the entries.

use std::{collections::BTreeMap, iter::once, ops::Deref, sync::Arc};

use monty_heap::HeapObject;
pub(crate) use monty_heap::{HeapId, StableHeap};
use monty_types::{MontyUuid, ResourceTracker};
use ref_cast::RefCast;
use serde::{de::Error as _, ser::SerializeStruct};

use crate::{
    asyncio::{Awaiter, ExternalFutureState, GatherState, TaskFutureState, WaitFutureState},
    types::{ExtFunction, HostClassType, TimeZone, Tuple, TypeRef, decimal::py_context::DecimalSlot},
    value::Value,
};
// Re-export items moved to `heap_traits` so that `crate::heap::DropGuard` etc. continue
// to resolve (used by the `defer_drop!` macros and throughout the codebase).
pub(crate) use crate::{
    heap_data::HeapData,
    heap_traits::{ContainsHeap, DropGuard, DropWithContext, HeapItem},
};

/// The arena of Python heap objects.
pub(crate) type Heap = monty_heap::Heap<HeapData>;
/// Branded, scoped access to the Python heap; see [`monty_heap::HeapReader`].
pub(crate) type HeapReader<'a> = monty_heap::HeapReader<'a, HeapData>;
/// Stable, branded pointer to a Python heap slot.
pub(crate) type HeapPtr<'a> = monty_heap::HeapPtr<'a, HeapData>;
/// A Python heap entry: payload plus refcount, reader count and collector colour.
pub(crate) type HeapEntry = monty_heap::HeapEntry<HeapData>;

/// The empty tuple is a singleton which is allocated at startup.
const EMPTY_TUPLE_ID: HeapId = HeapId::from_index(0);

/// What one heap entry costs, payload and bookkeeping together.
///
/// For preflighting a burst of allocations whose count is caller-controlled:
/// charging only the payloads would under-count by the refcount, reader count
/// and collector colour every entry also carries.
pub(crate) const HEAP_ENTRY_SIZE: usize = size_of::<HeapEntry>();

/// A typed, identity-free view protected by a [`HeapReader`].
///
/// Complete heap objects are exposed as [`HeapObjectRead`]; this lower-level
/// handle also supports projected fields and data protected by `protect`.
#[derive(RefCast)]
#[repr(transparent)]
pub struct HeapRead<'a, T: ?Sized>(monty_heap::HeapRead<'a, T>);

impl<'a, T: ?Sized> HeapRead<'a, T> {
    /// Borrows the value while both this handle and the reader remain borrowed.
    ///
    /// Borrowing the handle also keeps protected external data and projection sources alive.
    pub fn get<'r>(&'r self, reader: &'r HeapReader<'a>) -> &'r T {
        self.0.get(reader)
    }
}

/// Aliasable mutable-access capability, used only through shared references.
///
/// The matching reader serializes payload access. Owners expose no `DerefMut`,
/// extraction or cloning API: replacing this capability could detach its pointer
/// from the source lifetime or reader count held by its owner.
#[derive(RefCast)]
#[repr(transparent)]
pub struct HeapReadMut<'a, T: ?Sized>(monty_heap::HeapReadMut<'a, T>);

impl<'a, T: ?Sized> Deref for HeapReadMut<'a, T> {
    type Target = HeapRead<'a, T>;

    fn deref(&self) -> &Self::Target {
        HeapRead::ref_cast(&self.0)
    }
}

impl<'a, T: ?Sized> HeapReadMut<'a, T> {
    /// Exclusively borrows the payload, not the capability; aliases share the reader lock.
    pub fn get_mut<'r>(&'r self, reader: &'r mut HeapReader<'a>) -> &'r mut T {
        self.0.get_mut(reader)
    }
}

/// A typed read handle for a Python object stored in a specific heap entry.
///
/// Unlike [`HeapRead`], this always represents the complete object rather than
/// protected external data or a projected field, so its [`HeapId`] is available
/// to operations that need Python identity or an owned reference to `self`.
pub struct HeapObjectRead<'a, T: ?Sized>(monty_heap::HeapObjectRead<'a, T>);

impl<'a, T: ?Sized> HeapObjectRead<'a, T> {
    /// Returns the heap entry containing this object.
    pub fn id(&self) -> HeapId {
        self.0.id()
    }

    /// Returns a new owned reference to this object.
    pub fn clone_value(&self, heap: &HeapReader<'a>) -> Value {
        heap.inc_ref(self.id());
        Value::Ref(self.id())
    }
}

impl<'a, T: ?Sized> Deref for HeapObjectRead<'a, T> {
    type Target = HeapReadMut<'a, T>;

    fn deref(&self) -> &Self::Target {
        HeapReadMut::ref_cast(&self.0)
    }
}

/// Read-only payload access, including projections that must re-resolve their storage.
///
/// A vector may be replaced between accesses through another capability;
/// its projection must borrow the current allocation rather than cache a pointer.
pub(crate) trait HeapView<'a, T: ?Sized> {
    /// Borrows the current payload for the joint lifetime of the view and reader.
    fn get<'r>(&'r self, reader: &'r HeapReader<'a>) -> &'r T;
}

impl<'a, T: ?Sized> HeapView<'a, T> for HeapRead<'a, T> {
    fn get<'r>(&'r self, reader: &'r HeapReader<'a>) -> &'r T {
        self.get(reader)
    }
}

impl<'a, T> HeapRead<'a, Vec<T>> {
    /// Projects the current vector buffer without retaining its allocation address.
    pub fn as_slice(&self) -> HeapSliceRead<'_, 'a, T> {
        HeapSliceRead { source: self }
    }
}

/// A vector projection that observes buffer replacement between reader borrows.
pub struct HeapSliceRead<'source, 'a, T> {
    source: &'source HeapRead<'a, Vec<T>>,
}

impl<'a, T> HeapView<'a, [T]> for HeapSliceRead<'_, 'a, T> {
    fn get<'r>(&'r self, reader: &'r HeapReader<'a>) -> &'r [T] {
        self.source.get(reader).as_slice()
    }
}

/// Shared capability whose source borrow stays alive through every payload access.
pub struct BorrowedHeapRead<'original, 'a, U: ?Sized>(monty_heap::BorrowedHeapRead<'original, 'a, U>);

impl<'a, U: ?Sized> Deref for BorrowedHeapRead<'_, 'a, U> {
    type Target = HeapRead<'a, U>;

    fn deref(&self) -> &Self::Target {
        HeapRead::ref_cast(&self.0)
    }
}

/// Helper for `heap_read_ref_as_field`; callers must uphold `monty_heap::HeapRead::cast_as_member_ref`'s contract.
#[expect(unsafe_code, reason = "forwards the field projection's safety contract")]
pub(crate) unsafe fn cast_as_member_ref_type_hinted<'r, 'a, T, U>(
    heap_read: &'r HeapRead<'a, T>,
    offset: usize,
    _type_hint: impl for<'s> Fn(&'s HeapRead<'a, T>) -> *const U,
) -> BorrowedHeapRead<'r, 'a, U> {
    // SAFETY: (DH) - caller upholds `cast_as_member_ref` contract
    BorrowedHeapRead(unsafe { heap_read.0.cast_as_member_ref(offset) })
}

macro_rules! heap_read_ref_as_field {
    ($heap_read:ident, $ty:ty, $field:tt) => {{
        let offset = std::mem::offset_of!($ty, $field);
        #[expect(unreachable_code)]
        let type_hint = |read: &$crate::heap::HeapRead<'_, $ty>| &raw const read.get(unreachable!()).$field;
        // SAFETY: (DH)
        //  - `std::mem::offset_of!` guarantees there is a field at fixed offset
        //  - `type_hint` guarantees that the field is of type `U` for the safety contract
        #[expect(unsafe_code)]
        unsafe {
            $crate::heap::cast_as_member_ref_type_hinted($heap_read, offset, type_hint)
        }
    }};
}

pub(crate) use heap_read_ref_as_field;

/// Mutable capability backed by a source borrow, never exposing its inner handle mutably.
pub struct BorrowedHeapReadMut<'original, 'a, U: ?Sized>(monty_heap::BorrowedHeapReadMut<'original, 'a, U>);

impl<'a, U: ?Sized> Deref for BorrowedHeapReadMut<'_, 'a, U> {
    type Target = HeapReadMut<'a, U>;

    fn deref(&self) -> &Self::Target {
        HeapReadMut::ref_cast(&self.0)
    }
}

/// Helper for `heap_read_ref_as_field_mut`; callers must uphold `monty_heap::HeapReadMut::cast_as_member_ref_mut`'s contract.
#[expect(unsafe_code, reason = "forwards the field projection's safety contract")]
pub(crate) unsafe fn cast_as_member_ref_mut_type_hinted<'r, 'a, T, U>(
    heap_read: &'r HeapReadMut<'a, T>,
    offset: usize,
    _type_hint: impl for<'s> Fn(&'s HeapRead<'a, T>) -> *const U,
) -> BorrowedHeapReadMut<'r, 'a, U> {
    // SAFETY: (DH) - caller upholds `cast_as_member_ref_mut` contract
    BorrowedHeapReadMut(unsafe { heap_read.0.cast_as_member_ref_mut(offset) })
}

macro_rules! heap_read_ref_as_field_mut {
    ($heap_read:ident, $ty:ty, $field:tt) => {{
        let offset = std::mem::offset_of!($ty, $field);
        #[expect(unreachable_code)]
        let type_hint = |read: &$crate::heap::HeapRead<'_, $ty>| &raw const read.get(unreachable!()).$field;
        // SAFETY: (DH)
        //  - `std::mem::offset_of!` guarantees there is a field at fixed offset
        //  - `type_hint` guarantees that the field is of type `U` for the safety contract
        #[expect(unsafe_code)]
        unsafe {
            $crate::heap::cast_as_member_ref_mut_type_hinted($heap_read, offset, type_hint)
        }
    }};
}

pub(crate) use heap_read_ref_as_field_mut;

macro_rules! heap_storage_value {
    (inline $value:expr) => {
        $value
    };
    (boxed $value:expr) => {
        Box::new($value)
    };
}

/// Maps a concrete Rust payload to its heap representation and typed read variant.
///
/// Implementations are generated from `heap_data::heap_payloads`, keeping each
/// payload's storage conversion and typed read extraction in the central registry.
pub(crate) trait HeapPayload: Sized {
    /// Wraps this payload in its corresponding `HeapData` variant.
    fn into_heap_data(self) -> HeapData;

    /// Borrows this payload from its matching heap variant.
    fn from_heap_data(data: &HeapData) -> Option<&Self>;

    /// Extracts this payload's typed handle from a dynamic heap read.
    fn try_from_read(read: HeapReadOutput<'_>) -> Result<HeapObjectRead<'_, Self>, HeapReadOutput<'_>>;
}

macro_rules! define_heap_read_support {
    ($(
        $(#[$meta:meta])*
        $variant:ident($storage:ident $payload:ty)
    ),* $(,)?) => {
        /// A type-safe read handle for any payload stored in the heap.
        /// Variants mirror `HeapData`, which carries their docs; its serde attributes
        /// would not compile here, so the registry's attributes are not repeated.
        pub enum HeapReadOutput<'a> {
            $(
                $variant(HeapObjectRead<'a, $payload>),
            )*
        }

        impl HeapReadOutput<'_> {
            /// Returns the heap entry containing the complete dynamically read object.
            pub fn id(&self) -> HeapId {
                match self {
                    $(Self::$variant(value) => value.id(),)*
                }
            }
        }

        $(
            impl HeapPayload for $payload {
                #[inline]
                fn into_heap_data(self) -> HeapData {
                    HeapData::$variant(heap_storage_value!($storage self))
                }

                #[inline]
                fn from_heap_data(data: &HeapData) -> Option<&Self> {
                    if let HeapData::$variant(payload) = data { Some(payload) } else { None }
                }

                #[inline]
                fn try_from_read(
                    read: HeapReadOutput<'_>,
                ) -> Result<HeapObjectRead<'_, Self>, HeapReadOutput<'_>> {
                    if let HeapReadOutput::$variant(value) = read {
                        Ok(value)
                    } else {
                        Err(read)
                    }
                }
            }
        )*

    };
}

crate::heap_data::heap_payloads!(define_heap_read_support);

/// Projects a payload field into its typed guard, loading boxed payloads through their box.
///
/// Only `HeapObject::read` uses it, on the payload of the variant it matched from `data()`.
macro_rules! heap_project {
    (inline $ptr:expr, $id:expr, $reader:expr, $value:expr) => {
        // SAFETY: `$value` is the payload of the variant `data()` holds.
        unsafe { $ptr.project($id, $reader, $value) }
    };
    (boxed $ptr:expr, $id:expr, $reader:expr, $value:expr) => {
        // SAFETY: `$value` is the boxed payload of the variant `data()` holds.
        unsafe { $ptr.project_boxed($id, $reader, $value) }
    };
}

/// A newly allocated heap object with its initial owned reference.
///
/// Typed access is created lazily by [`Self::read`], so transferring an allocation
/// directly into a `Value` or raw ID does not touch the entry's reader count.
#[must_use = "the allocation's initial reference must be transferred"]
pub struct HeapAllocation<'a, T> {
    id: HeapId,
    ptr: HeapPtr<'a>,
    read: Option<HeapObjectRead<'a, T>>,
}

impl<'a, T: HeapPayload> HeapAllocation<'a, T> {
    /// Returns the allocated object's identity without transferring ownership.
    pub fn id(&self) -> HeapId {
        self.id
    }

    /// Creates the typed read handle on first access and reuses it thereafter.
    pub fn read(&mut self, heap: &HeapReader<'a>) -> &mut HeapObjectRead<'a, T> {
        let id = self.id;
        let ptr = self.ptr;
        self.read.get_or_insert_with(|| {
            T::try_from_read(<HeapData as HeapObject>::read(ptr, id, heap))
                .unwrap_or_else(|_| unreachable!("allocated payload has its registered type"))
        })
    }

    /// Transfers the allocation's initial reference into a `Value`.
    pub fn into_value(self) -> Value {
        Value::Ref(self.into_id())
    }

    /// Transfers the allocation's initial reference as an owned raw ID.
    pub fn into_id(mut self) -> HeapId {
        let id = self.id();
        drop(self.read.take());
        id
    }
}

impl<C: ContainsHeap, T> DropWithContext<C> for HeapAllocation<'_, T> {
    fn drop_with(mut self, ctx: &mut C) {
        drop(self.read.take());
        Value::Ref(self.id).drop_with(ctx);
    }
}

/// Python-specific operations on a [`HeapReader`].
pub(crate) trait HeapReaderExt<'a> {
    /// Reads `id` as the requested concrete payload type.
    ///
    /// Returns `None` when the live entry stores a different payload type.
    fn read_as<T: HeapPayload>(&self, id: HeapId) -> Option<HeapObjectRead<'a, T>>;

    /// Allocates a concrete payload and returns an owning, typed handle to it.
    ///
    /// The allocation's initial reference must eventually be transferred with
    /// `into_value`/`into_id`, or released by guarding the handle with `DropGuard`.
    fn allocate_as<T: HeapPayload>(&self, value: T) -> HeapAllocation<'a, T>;

    /// Returns the sync or async external function for `name`, reusing a live object when possible.
    /// The cache holds no reference of its own.
    fn get_ext_function(&mut self, name: &str, is_async: bool) -> Value;

    /// Returns the boundary UUID of a live class or instance, assigning and indexing it on first use.
    fn boundary_uuid(&mut self, id: HeapId) -> MontyUuid;

    /// Allocates and indexes a host class type. Callers must check [`HeapExt::resolve_host_type`] first.
    fn allocate_host_type(&mut self, ty: HostClassType) -> HeapId;

    /// Returns an owned reference to the cached `datetime.timezone.utc` singleton.
    fn get_timezone_utc(&mut self) -> Value;

    /// Stores an owned reference to a decimal context and returns the previous owned reference.
    #[must_use]
    fn replace_decimal_context(&mut self, slot: DecimalSlot, id: HeapId) -> Option<HeapId>;

    /// Brands a shared external borrow without granting mutable access to its source.
    fn protect<'t, U: ?Sized>(&mut self, value: &'t U) -> BorrowedHeapRead<'t, 'a, U>;

    /// Brands an exclusive external borrow; payload access is serialized by this reader.
    fn protect_mut<'t, U: ?Sized>(&mut self, value: &'t mut U) -> BorrowedHeapReadMut<'t, 'a, U>;

    /// Returns live heap entries unreachable from `roots`, with each entry's type.
    ///
    /// `run_ref_counts` uses this to prove a test leaked nothing: an entry that is
    /// alive but reachable from no named variable is a missed `drop_with`. The
    /// session's decimal contexts are owned by the heap and count as roots.
    #[cfg(feature = "ref-count-return")]
    fn unreachable_entries(&self, roots: impl IntoIterator<Item = HeapId>) -> Vec<(HeapId, TypeRef)>;
}

impl<'a> HeapReaderExt<'a> for HeapReader<'a> {
    fn read_as<T: HeapPayload>(&self, id: HeapId) -> Option<HeapObjectRead<'a, T>> {
        T::try_from_read(self.read(id)).ok()
    }

    fn allocate_as<T: HeapPayload>(&self, value: T) -> HeapAllocation<'a, T> {
        let (id, ptr) = self.allocate_with_ptr(value.into_heap_data());
        HeapAllocation { id, ptr, read: None }
    }

    fn get_ext_function(&mut self, name: &str, is_async: bool) -> Value {
        if let Some(id) = self
            .extra()
            .ext_function_cache
            .get(name)
            .and_then(|slots| slots.get(is_async))
        {
            self.inc_ref(id);
            Value::Ref(id)
        } else {
            let function = ExtFunction::new(name, is_async);
            let cache_key = function.cache_key();
            let id = self.allocate(HeapData::ExtFunction(function));
            let slot = self
                .extra_mut()
                .ext_function_cache
                .entry(cache_key)
                .or_default()
                .slot_mut(is_async);
            debug_assert!(slot.is_none());
            *slot = Some(id);
            Value::Ref(id)
        }
    }

    fn boundary_uuid(&mut self, id: HeapId) -> MontyUuid {
        let uuid = match self.read(id) {
            HeapReadOutput::Instance(instance) => instance.get_mut(self).boundary_uuid(),
            HeapReadOutput::Class(class) => class.get_mut(self).boundary_uuid(),
            _ => unreachable!("HeapReader::boundary_uuid: only classes and instances carry a boundary uuid"),
        };
        self.extra_mut().boundary_index.insert(uuid, id);
        uuid
    }

    fn allocate_host_type(&mut self, ty: HostClassType) -> HeapId {
        let uuid = ty.type_id();
        let id = self.allocate(HeapData::HostClassType(Box::new(ty)));
        let previous = self.extra_mut().host_type_index.insert(uuid, id);
        debug_assert!(
            previous.is_none(),
            "HeapReader::allocate_host_type: class {uuid} already has a type object"
        );
        id
    }

    fn get_timezone_utc(&mut self) -> Value {
        if let Some(id) = self.extra().timezone_utc {
            self.inc_ref(id);
            Value::Ref(id)
        } else {
            let tz = TimeZone::utc();
            let id = self.allocate(HeapData::TimeZone(tz));
            // The singleton cache owns a reference in addition to the caller's.
            self.inc_ref(id);
            self.extra_mut().timezone_utc = Some(id);
            Value::Ref(id)
        }
    }

    fn replace_decimal_context(&mut self, slot: DecimalSlot, id: HeapId) -> Option<HeapId> {
        self.extra_mut().decimal_contexts[slot as usize].replace(id)
    }

    fn protect<'t, U: ?Sized>(&mut self, value: &'t U) -> BorrowedHeapRead<'t, 'a, U> {
        BorrowedHeapRead(monty_heap::BorrowedHeapRead::protect(self, value))
    }

    fn protect_mut<'t, U: ?Sized>(&mut self, value: &'t mut U) -> BorrowedHeapReadMut<'t, 'a, U> {
        BorrowedHeapReadMut(monty_heap::BorrowedHeapReadMut::protect(self, value))
    }

    #[cfg(feature = "ref-count-return")]
    fn unreachable_entries(&self, roots: impl IntoIterator<Item = HeapId>) -> Vec<(HeapId, TypeRef)> {
        let held = self.extra().decimal_contexts.iter().flatten().copied();
        self.unreachable_ids(roots.into_iter().chain(held))
            .into_iter()
            .map(|id| (id, self.get(id).py_type()))
            .collect()
    }
}

/// Python-specific queries on a [`Heap`], also reachable through a [`HeapReader`].
pub(crate) trait HeapExt {
    /// Returns the singleton empty tuple with a new owned reference.
    ///
    /// In Python, `() is ()` is always `True` because empty tuples are interned.
    fn get_empty_tuple(&self) -> Value;

    /// The live sandbox class or instance that crossed to the host as `uuid`,
    /// if it still exists; the index holds no reference, so the returned id is
    /// borrowed.
    fn resolve_boundary_uuid(&self, uuid: &MontyUuid) -> Option<HeapId>;

    /// The live type object for the host class `uuid`, if the sandbox holds
    /// one; the index owns no reference, so the returned id is borrowed.
    fn resolve_host_type(&self, uuid: &MontyUuid) -> Option<HeapId>;

    /// The heap-owned `decimal` context in `slot`, if it has been created.
    ///
    /// The id is borrowed: callers handing it out as a `Value` must `inc_ref` it.
    fn decimal_context(&self, slot: DecimalSlot) -> Option<HeapId>;
}

impl HeapExt for Heap {
    fn get_empty_tuple(&self) -> Value {
        self.inc_ref(EMPTY_TUPLE_ID);
        Value::Ref(EMPTY_TUPLE_ID)
    }

    fn resolve_boundary_uuid(&self, uuid: &MontyUuid) -> Option<HeapId> {
        self.extra().boundary_index.get(uuid).copied()
    }

    fn resolve_host_type(&self, uuid: &MontyUuid) -> Option<HeapId> {
        self.extra().host_type_index.get(uuid).copied()
    }

    fn decimal_context(&self, slot: DecimalSlot) -> Option<HeapId> {
        self.extra().decimal_contexts[slot as usize]
    }
}

/// Singletons and weak indexes kept beside the Python heap's entries.
#[derive(Debug, Default)]
pub(crate) struct PyHeapState {
    /// Cached HeapId for the `datetime.timezone.utc` singleton, owning one reference.
    timezone_utc: Option<HeapId>,
    /// Owned references to the session's `decimal` contexts, indexed by [`DecimalSlot`].
    ///
    /// Created lazily by `types::decimal::py_context`. Kept with the heap rather than on the
    /// VM so the current context outlives each VM, as the heap does across REPL feeds and dumps.
    decimal_contexts: [Option<HeapId>; DecimalSlot::COUNT],
    /// Live sync and async external functions indexed by name without owning heap references.
    ///
    /// Uses `BTreeMap` to avoid large residual capacity from spikes of `ExtFunction` allocations.
    ext_function_cache: BTreeMap<Arc<str>, ExtFunctionSlots>,
    /// Live sandbox classes and instances by boundary uuid, so a value the host
    /// hands back resolves to the original object. Weak: cleared when the object
    /// is freed, rebuilt on restore.
    boundary_index: BTreeMap<MontyUuid, HeapId>,
    /// Live host class type objects by class uuid — one `HostClassType` entry
    /// per host class, shared by its instances and `type(x)`. Weak like the others.
    host_type_index: BTreeMap<MontyUuid, HeapId>,
}

/// The live sync and async `ExtFunction`s sharing one name, each held
/// separately so a sync and an async host function with that name stay distinct.
#[derive(Debug, Default)]
struct ExtFunctionSlots {
    sync: Option<HeapId>,
    async_fn: Option<HeapId>,
}

impl ExtFunctionSlots {
    /// The slot for the sync or async function.
    fn slot_mut(&mut self, is_async: bool) -> &mut Option<HeapId> {
        if is_async { &mut self.async_fn } else { &mut self.sync }
    }

    /// The live function of the requested kind, if any.
    fn get(&self, is_async: bool) -> Option<HeapId> {
        if is_async { self.async_fn } else { self.sync }
    }
}

/// Removes `key`'s entry from a weak index only if it still points at `id`
/// (a restored dump may hold duplicates).
fn remove_weak_entry(index: &mut BTreeMap<MontyUuid, HeapId>, key: &MontyUuid, id: HeapId) {
    if index.get(key) == Some(&id) {
        index.remove(key);
    }
}

impl HeapObject for HeapData {
    type Extra = PyHeapState;
    type Read<'a> = HeapReadOutput<'a>;

    fn initial_entries() -> Vec<Self> {
        // The empty-tuple singleton's single heap-owned reference keeps it alive forever.
        vec![Self::Tuple(Tuple::default())]
    }

    #[expect(unsafe_code, reason = "projects the payload of the variant it matched")]
    fn read<'a>(ptr: HeapPtr<'a>, id: HeapId, reader: &HeapReader<'a>) -> HeapReadOutput<'a> {
        macro_rules! read_heap_payload {
            ($(
                $(#[$meta:meta])*
                $variant:ident($storage:ident $payload:ty)
            ),* $(,)?) => {
                match ptr.data(reader) {
                    $(
                        HeapData::$variant(value) => HeapReadOutput::$variant(
                            HeapObjectRead(heap_project!($storage ptr, id, reader, value))
                        ),
                    )*
                }
            };
        }

        crate::heap_data::heap_payloads!(read_heap_payload)
    }

    fn is_gc_tracked(&self) -> bool {
        Self::is_gc_tracked(self)
    }

    fn for_each_child_id(&self, on_child: impl FnMut(HeapId)) {
        for_each_child_id(self, on_child);
    }

    fn dec_ref_ids(&mut self, stack: &mut Vec<HeapId>) {
        py_dec_ref_ids_for_data(self, stack);
    }

    fn on_free(&mut self, extra: &mut PyHeapState, id: HeapId) {
        match self {
            Self::ExtFunction(function) => {
                let name = function.cache_key();
                if let Some(slots) = extra.ext_function_cache.get_mut(&name) {
                    let slot = slots.slot_mut(function.is_async());
                    if *slot == Some(id) {
                        *slot = None;
                    }
                    if slots.sync.is_none() && slots.async_fn.is_none() {
                        extra.ext_function_cache.remove(&name);
                    }
                }
            }
            Self::Instance(instance) => {
                if let Some(uuid) = instance.uuid() {
                    remove_weak_entry(&mut extra.boundary_index, &uuid, id);
                }
            }
            Self::Class(class) => {
                if let Some(uuid) = class.uuid() {
                    remove_weak_entry(&mut extra.boundary_index, &uuid, id);
                }
            }
            Self::HostClassType(ty) => remove_weak_entry(&mut extra.host_type_index, &ty.type_id(), id),
            _ => {}
        }
    }

    fn on_restore(&mut self, extra: &mut PyHeapState, id: HeapId) {
        match self {
            Self::ExtFunction(function) => {
                *extra
                    .ext_function_cache
                    .entry(function.cache_key())
                    .or_default()
                    .slot_mut(function.is_async()) = Some(id);
            }
            Self::Instance(instance) => {
                if let Some(uuid) = instance.uuid() {
                    extra.boundary_index.insert(uuid, id);
                }
            }
            Self::Class(class) => {
                if let Some(uuid) = class.uuid() {
                    extra.boundary_index.insert(uuid, id);
                }
            }
            Self::HostClassType(ty) => {
                extra.host_type_index.insert(ty.type_id(), id);
            }
            _ => {}
        }
    }
}

impl ContainsHeap for HeapReader<'_> {
    fn heap(&self) -> &Heap {
        self
    }

    fn dec_ref(&mut self, id: HeapId) {
        HeapReader::dec_ref(self, id);
    }

    fn with_reader<R>(&mut self, f: impl FnOnce(&mut HeapReader<'_>) -> R) -> R {
        f(self)
    }
}

#[cfg(test)]
impl ContainsHeap for Heap {
    fn heap(&self) -> &Heap {
        self
    }

    fn dec_ref(&mut self, id: HeapId) {
        self.with_reader(|reader| reader.dec_ref(id));
    }

    fn with_reader<R>(&mut self, f: impl FnOnce(&mut HeapReader<'_>) -> R) -> R {
        HeapReader::with(self, &ResourceTracker::default(), &mut (), |reader, ()| f(reader))
    }
}

/// The arena and tracker owned by a session or suspended run.
///
/// Stores both in the original `Heap` dump record for snapshot compatibility.
#[derive(Debug)]
pub(crate) struct TrackedHeap {
    pub(crate) heap: Heap,
    pub(crate) tracker: ResourceTracker,
}

impl TrackedHeap {
    /// Creates execution storage with the given tracker and initial heap capacity.
    pub(crate) fn new(capacity: usize, tracker: ResourceTracker) -> Self {
        Self {
            heap: Heap::new(capacity),
            tracker,
        }
    }

    /// Runs an operation with the session's arena and tracker branded together.
    pub(crate) fn with<R, D: ?Sized>(
        &mut self,
        data: &mut D,
        f: impl for<'a> FnOnce(&'a mut HeapReader<'a>, &'a mut D) -> R,
    ) -> R {
        HeapReader::with(&mut self.heap, &self.tracker, data, f)
    }
}

impl Deref for TrackedHeap {
    type Target = Heap;

    fn deref(&self) -> &Heap {
        &self.heap
    }
}

impl ContainsHeap for TrackedHeap {
    fn heap(&self) -> &Heap {
        &self.heap
    }

    fn dec_ref(&mut self, id: HeapId) {
        self.with_reader(|reader| reader.dec_ref(id));
    }

    fn with_reader<R>(&mut self, f: impl FnOnce(&mut HeapReader<'_>) -> R) -> R {
        self.with(&mut (), |reader, ()| f(reader))
    }
}

impl serde::Serialize for TrackedHeap {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut state = serializer.serialize_struct("Heap", 6)?;
        state.serialize_field("entries", &self.heap.entries())?;
        state.serialize_field("tracker", &self.tracker)?;
        state.serialize_field("purple_count", &self.heap.purple_count())?;
        state.serialize_field("allocations_since_gc", &self.heap.get_allocations_since_gc())?;
        state.serialize_field("timezone_utc", &self.heap.extra().timezone_utc)?;
        state.serialize_field("decimal_contexts", &self.heap.extra().decimal_contexts)?;
        state.end()
    }
}

impl<'de> serde::Deserialize<'de> for TrackedHeap {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        #[derive(serde::Deserialize)]
        struct HeapFields {
            entries: StableHeap<HeapEntry>,
            tracker: ResourceTracker,
            purple_count: usize,
            allocations_since_gc: u32,
            timezone_utc: Option<HeapId>,
            #[serde(default)]
            decimal_contexts: [Option<HeapId>; DecimalSlot::COUNT],
        }
        let fields = HeapFields::deserialize(deserializer)?;
        let state = PyHeapState {
            timezone_utc: fields.timezone_utc,
            decimal_contexts: fields.decimal_contexts,
            ..PyHeapState::default()
        };
        let heap = Heap::restore(fields.entries, fields.purple_count, fields.allocations_since_gc, state)
            .map_err(D::Error::custom)?;
        Ok(Self {
            heap,
            tracker: fields.tracker,
        })
    }
}

/// Walks the GC-relevant children of a `HeapData` value and calls `on_child`
/// for each contained `HeapId`.
///
/// The cycle collector's mark/scan phases use this directly, combining the
/// child-id iteration with a `HeapId → HeapPtr` conversion in the closure
/// body — that's why this is closure-shaped rather than producing a `Vec`.
/// [`py_dec_ref_ids_for_data`] mirrors the same match arms for the
/// freeing/decref paths; the two must stay in sync.
fn for_each_child_id<F: FnMut(HeapId)>(data: &HeapData, mut on_child: F) {
    match data {
        HeapData::List(list) => list.for_each_child_id(on_child),
        // MUST report exactly the same ids as `Deque::py_dec_ref_ids` — reporting
        // fewer leaks, reporting more is a use-after-free.
        HeapData::Deque(deque) => {
            if !deque.contains_refs() {
                return;
            }
            for value in deque.iter() {
                if let Value::Ref(id) = value {
                    on_child(*id);
                }
            }
        }
        HeapData::Tuple(tuple) => {
            // Skip iteration if no refs - GC optimization for tuples of primitives
            if !tuple.contains_refs() {
                return;
            }
            for value in tuple.as_slice() {
                if let Value::Ref(id) = value {
                    on_child(*id);
                }
            }
        }
        HeapData::NamedTuple(nt) => {
            for name in once(nt.name_either()).chain(nt.field_names()) {
                if let Some(id) = name.heap_id() {
                    on_child(id);
                }
            }
            // Report the owned reference to the class object (factory instances
            // only) before the `contains_refs` early-out — that flag is computed
            // from `items` alone, so an all-primitive instance like `Point(1, 2)`
            // still has a live class edge. MUST report exactly the same ids as
            // `NamedTuple::py_dec_ref_ids`.
            if let Some(class_id) = nt.class_id() {
                on_child(class_id);
            }
            // Skip iteration if no refs - GC optimization for namedtuples of primitives
            if !nt.contains_refs() {
                return;
            }
            for value in nt.as_vec() {
                if let Value::Ref(id) = value {
                    on_child(*id);
                }
            }
        }
        // A namedtuple *class* owns its default values and its `__module__`.
        // MUST report the same ids as `NamedTupleClass::py_dec_ref_ids`.
        HeapData::NamedTupleClass(class) => {
            for name in once(class.name_either()).chain(class.field_names()) {
                if let Some(id) = name.heap_id() {
                    on_child(id);
                }
            }
            if !class.contains_refs() {
                return;
            }
            for value in class.defaults().iter().chain(once(class.module())) {
                if let Value::Ref(id) = value {
                    on_child(*id);
                }
            }
        }
        HeapData::Dict(dict) => {
            // Report the default_factory (a defaultdict with a heap-ref factory,
            // e.g. a lambda) before the `has_refs` early-out. MUST report exactly
            // the same ids as `Dict::py_dec_ref_ids`: reporting fewer leaks,
            // reporting more is a use-after-free.
            if let Some(Value::Ref(id)) = dict.default_factory() {
                on_child(*id);
            }
            // Skip iteration if no refs - major GC optimization for dicts of primitives
            if !dict.has_refs() {
                return;
            }
            for (k, v) in dict {
                if let Value::Ref(id) = k {
                    on_child(*id);
                }
                if let Value::Ref(id) = v {
                    on_child(*id);
                }
            }
        }
        HeapData::DictKeysView(view) => {
            on_child(view.dict_id());
        }
        HeapData::DictItemsView(view) => {
            on_child(view.dict_id());
        }
        HeapData::DictValuesView(view) => {
            on_child(view.dict_id());
        }
        HeapData::Set(set) => {
            for value in set.storage().iter() {
                if let Value::Ref(id) = value {
                    on_child(*id);
                }
            }
        }
        HeapData::FrozenSet(frozenset) => {
            for value in frozenset.storage().iter() {
                if let Value::Ref(id) = value {
                    on_child(*id);
                }
            }
        }
        HeapData::Closure(closure) => {
            // Add captured cells to work list
            for cell_id in &closure.cells {
                on_child(*cell_id);
            }
            // Add default values that are heap references
            for default in &closure.defaults {
                if let Value::Ref(id) = default {
                    on_child(*id);
                }
            }
            if let Some(globals) = closure.globals {
                on_child(globals);
            }
        }
        HeapData::FunctionDefaults(fd) => {
            // Add default values that are heap references
            for default in &fd.defaults {
                if let Value::Ref(id) = default {
                    on_child(*id);
                }
            }
            if let Some(globals) = fd.globals {
                on_child(globals);
            }
        }
        HeapData::Cell(cell) => {
            // Cell can contain a reference to another heap value
            if let Value::Ref(id) = &cell.0 {
                on_child(*id);
            }
        }
        HeapData::HostClass(dc) => {
            // The owned class entry, then the attrs Dict — MUST report exactly
            // the same ids as `HostClass::py_dec_ref_ids`.
            on_child(dc.class_id());
            for (k, v) in dc.attrs() {
                if let Value::Ref(id) = k {
                    on_child(*id);
                }
                if let Value::Ref(id) = v {
                    on_child(*id);
                }
            }
        }
        HeapData::HostClassType(t) => {
            if let Some(id) = t.name_either().heap_id() {
                on_child(id);
            }
            // Eager class attrs can hold containers the sandbox can reach
            // (`Klass.data`) and mutate to close a cycle back to this type
            // object, so they must be traced like `HostClass` attrs.
            for (k, v) in t.attrs() {
                if let Value::Ref(id) = k {
                    on_child(*id);
                }
                if let Value::Ref(id) = v {
                    on_child(*id);
                }
            }
        }
        HeapData::Class(class) => {
            if let Some(id) = class.name().heap_id() {
                on_child(id);
            }
            // Count each owned edge as in `Class::py_dec_ref_ids`, even if the metaclass is also a base.
            if let TypeRef::Class(id) = class.metaclass() {
                on_child(id);
            }
            for base in class.bases() {
                if let Some(id) = base.class_id() {
                    on_child(id);
                }
            }
            // The class namespace holds method/class-variable values.
            for (k, v) in class.namespace() {
                if let Value::Ref(id) = k {
                    on_child(*id);
                }
                if let Value::Ref(id) = v {
                    on_child(*id);
                }
            }
        }
        HeapData::Instance(instance) => {
            // An instance references its class plus its attribute dict's entries.
            on_child(instance.class());
            for (k, v) in instance.attrs() {
                if let Value::Ref(id) = k {
                    on_child(*id);
                }
                if let Value::Ref(id) = v {
                    on_child(*id);
                }
            }
        }
        HeapData::BuiltinDescriptor(d) => d.visit_children(&mut on_child),
        HeapData::BoundMethod(bm) => {
            if let Value::Ref(id) = &bm.instance {
                on_child(*id);
            }
            if let Value::Ref(id) = &bm.func {
                on_child(*id);
            }
        }
        HeapData::Super(proxy) => proxy.child_ids().for_each(on_child),
        HeapData::DataclassField(field) => {
            // A captured default or factory can reach back to the class the
            // field belongs to (`x: object = SomeInstanceOfIt`, or a factory
            // closure capturing the class), closing a cycle.
            for value in field.ref_children() {
                on_child(value);
            }
        }
        HeapData::DataclassMethod(method) => {
            // A generated `__init__` holds the captured defaults and factories,
            // which can reach back to the class it lives in.
            for id in method.ref_children() {
                on_child(id);
            }
        }
        HeapData::ListIterator(iter) => on_child(iter.list_id()),
        HeapData::DequeIterator(iter) => on_child(iter.deque_id()),
        HeapData::TupleIterator(iter) => on_child(iter.source_id()),
        HeapData::StringIterator(iter) => {
            if let Some(id) = iter.source_id() {
                on_child(id);
            }
        }
        HeapData::BytesIterator(iter) => {
            if let Some(id) = iter.source_id() {
                on_child(id);
            }
        }
        HeapData::RangeIterator(_) => {}
        HeapData::DictKeyIterator(iter) => on_child(iter.source_id()),
        HeapData::DictItemIterator(iter) => on_child(iter.source_id()),
        HeapData::DictValueIterator(iter) => on_child(iter.source_id()),
        HeapData::SetIterator(iter) => on_child(iter.source_id()),
        HeapData::SequenceIterator(iter) => {
            if let Some(id) = iter.source_id() {
                on_child(id);
            }
        }
        HeapData::CallableIterator(iter) => iter.for_each_child_id(on_child),
        HeapData::MapFilter(iter) => iter.for_each_child_id(on_child),
        HeapData::Generator(generator) => generator.for_each_child_id(on_child),
        HeapData::DirScan(scan) => scan.for_each_child_id(on_child),
        HeapData::Itertools(iter) => iter.for_each_child_id(on_child),
        HeapData::Csv(csv) => csv.for_each_child_id(on_child),
        HeapData::Partial(partial) => partial.for_each_child_id(on_child),
        HeapData::GenericAlias(alias) => alias.for_each_child_id(on_child),
        HeapData::Union(union) => union.for_each_child_id(on_child),
        HeapData::ForwardRef(forward_ref) => forward_ref.for_each_child_id(on_child),
        HeapData::TypeAdapter(adapter) => adapter.for_each_child_id(on_child),
        HeapData::LruCache(cache) => cache.for_each_child_id(on_child),
        // Attrs and, for a file module, its namespace dict.
        HeapData::Module(m) => m.for_each_child_id(on_child),
        HeapData::Coroutine(coro) => {
            // Add namespace values that are heap references
            for value in &coro.namespace {
                if let Value::Ref(id) = value {
                    on_child(*id);
                }
            }
            if let Some(globals) = coro.globals {
                on_child(globals);
            }
        }
        HeapData::GatherFuture(gather) => {
            // Add inc_ref'd item HeapIds. Both coroutines and external
            // futures are owned by the gather for its entire lifecycle.
            for item in &gather.items {
                on_child(*item);
            }
            // Walk per-state heap refs: in-flight slot results plus this
            // gather's own awaiter (if `GatherSlot`, it owns an inc_ref on
            // the outer gather), or the cached result list once the gather
            // has completed successfully. `Pending` and `Failed` carry no
            // heap refs.
            match &gather.state {
                GatherState::Awaited(awaited) => {
                    if let Some(id) = awaited.awaiter.heap_ref() {
                        on_child(id);
                    }
                    for result in awaited.results.iter().flatten() {
                        if let Value::Ref(id) = result {
                            on_child(*id);
                        }
                    }
                }
                GatherState::Completed(Value::Ref(id)) => on_child(*id),
                GatherState::Pending | GatherState::Failed(_) | GatherState::Completed(_) => {}
            }
        }
        HeapData::ExternalFuture(fut) => {
            // `Pending`'s awaiter may own an inc_ref on a gather, wait
            // future or task. `Resolved` owns the cached value, and a pending
            // sleep owns the `result` it will resolve with.
            if let Some(Value::Ref(id)) = &fut.sleep_result {
                on_child(*id);
            }
            match &fut.state {
                ExternalFutureState::Resolved(Value::Ref(id)) => on_child(*id),
                ExternalFutureState::Pending { awaiter: Some(awaiter) } => {
                    if let Some(id) = awaiter.heap_ref() {
                        on_child(id);
                    }
                }
                _ => {}
            }
        }
        HeapData::Task(task) => {
            on_child(task.coroutine_id);
            for awaiter in &task.awaiters {
                if let Some(id) = awaiter.heap_ref() {
                    on_child(id);
                }
            }
            if let TaskFutureState::Completed(Value::Ref(id)) = &task.state {
                on_child(*id);
            }
        }
        HeapData::WaitFuture(wait) => match &wait.state {
            WaitFutureState::Unawaited(unawaited) => {
                if let Value::Ref(id) = &unawaited.fs {
                    on_child(*id);
                }
                if let Some(Value::Ref(id)) = &unawaited.return_when {
                    on_child(*id);
                }
                if let Some(timer) = unawaited.timer {
                    on_child(timer);
                }
            }
            WaitFutureState::Pending(pending) => {
                for input in &pending.inputs {
                    on_child(*input);
                }
                if let Some(id) = pending.awaiter.as_ref().and_then(Awaiter::heap_ref) {
                    on_child(id);
                }
                if let Some(timer) = pending.timer {
                    on_child(timer);
                }
            }
            WaitFutureState::Consumed => {}
        },
        HeapData::DateTime(dt) => {
            // Aware datetimes retain a heap reference to the tzinfo object so that
            // `dt.tzinfo is tz` identity is preserved across attribute lookups.
            // GC must follow that reference, otherwise the timezone gets swept
            // while the datetime still points at the freed slot.
            if let Some(tz_id) = dt.tzinfo_ref() {
                on_child(tz_id);
            }
        }
        HeapData::Time(t) => {
            // Same retained-tzinfo contract as `DateTime` above.
            if let Some(tz_id) = t.tzinfo_ref() {
                on_child(tz_id);
            }
        }
        HeapData::OpenFile(file) => {
            // Kept in sync with `py_dec_ref_ids_for_data`: the file owns one
            // ref on its loaded buffer. (`OpenFile` is not GC-tracked today, so
            // this arm is not reached by the collector, but the two walkers must
            // mirror each other per the contract above.)
            if let Some(buffer_id) = file.buffer_id() {
                on_child(buffer_id);
            }
        }
        HeapData::ReMatch(m) => {
            // Mirror `py_dec_ref_ids_for_data`: a match holds one ref on its
            // shared subject string (`None` for an interned subject).
            if let Value::Ref(id) = m.subject_ref() {
                on_child(*id);
            }
        }
        // Mirror `py_dec_ref_ids_for_data`: both own references to decimal contexts.
        HeapData::DecimalSignalDict(dict) => on_child(dict.context_id()),
        HeapData::DecimalContextManager(manager) => manager.context_ids().for_each(on_child),
        // The owned `__cause__` / `__context__`; only a `StopIteration` that owns a value is GC-tracked.
        HeapData::Exception(exc) => {
            exc.owned_chain_ids().for_each(&mut on_child);
            // A `StopIteration` carries an arbitrary value.
            if let Some(Value::Ref(id)) = exc.value.as_deref() {
                on_child(*id);
            }
        }
        // Leaf types with no heap references
        _ => {}
    }
}

fn py_dec_ref_ids_for_data(data: &mut HeapData, stack: &mut Vec<HeapId>) {
    match data {
        HeapData::Str(s) => s.py_dec_ref_ids(stack),
        HeapData::Bytes(b) => b.py_dec_ref_ids(stack),
        HeapData::List(l) => l.py_dec_ref_ids(stack),
        HeapData::Deque(d) => d.py_dec_ref_ids(stack),
        HeapData::Tuple(t) => t.py_dec_ref_ids(stack),
        HeapData::NamedTuple(nt) => nt.py_dec_ref_ids(stack),
        HeapData::NamedTupleClass(class) => class.py_dec_ref_ids(stack),
        HeapData::Dict(d) => d.py_dec_ref_ids(stack),
        HeapData::DictKeysView(view) => view.py_dec_ref_ids(stack),
        HeapData::DictItemsView(view) => view.py_dec_ref_ids(stack),
        HeapData::DictValuesView(view) => view.py_dec_ref_ids(stack),
        HeapData::Set(s) => s.py_dec_ref_ids(stack),
        HeapData::FrozenSet(fs) => fs.py_dec_ref_ids(stack),
        HeapData::Closure(closure) => {
            // Decrement ref count for captured cells
            stack.extend(closure.cells.iter().copied());
            // Decrement ref count for default values that are heap references
            for default in &mut closure.defaults {
                default.py_dec_ref_ids(stack);
            }
            stack.extend(closure.globals);
        }
        HeapData::FunctionDefaults(fd) => {
            // Decrement ref count for default values that are heap references
            for default in &mut fd.defaults {
                default.py_dec_ref_ids(stack);
            }
            stack.extend(fd.globals);
        }
        HeapData::Cell(cell) => cell.0.py_dec_ref_ids(stack),
        HeapData::HostClass(dc) => dc.py_dec_ref_ids(stack),
        HeapData::HostClassType(t) => t.py_dec_ref_ids(stack),
        HeapData::Class(class) => class.py_dec_ref_ids(stack),
        HeapData::Instance(instance) => instance.py_dec_ref_ids(stack),
        HeapData::BuiltinDescriptor(d) => d.py_dec_ref_ids(stack),
        HeapData::BoundMethod(bm) => bm.py_dec_ref_ids(stack),
        HeapData::Super(proxy) => proxy.py_dec_ref_ids(stack),
        HeapData::DataclassField(field) => field.py_dec_ref_ids(stack),
        HeapData::DataclassMethod(method) => method.py_dec_ref_ids(stack),
        HeapData::DataclassParams(params) => params.py_dec_ref_ids(stack),
        HeapData::ListIterator(iter) => iter.py_dec_ref_ids(stack),
        HeapData::DequeIterator(iter) => iter.py_dec_ref_ids(stack),
        HeapData::TupleIterator(iter) => iter.py_dec_ref_ids(stack),
        HeapData::StringIterator(iter) => iter.py_dec_ref_ids(stack),
        HeapData::BytesIterator(iter) => iter.py_dec_ref_ids(stack),
        HeapData::RangeIterator(iter) => iter.py_dec_ref_ids(stack),
        HeapData::DictKeyIterator(iter) => iter.py_dec_ref_ids(stack),
        HeapData::DictItemIterator(iter) => iter.py_dec_ref_ids(stack),
        HeapData::DictValueIterator(iter) => iter.py_dec_ref_ids(stack),
        HeapData::SetIterator(iter) => iter.py_dec_ref_ids(stack),
        HeapData::SequenceIterator(iter) => iter.py_dec_ref_ids(stack),
        HeapData::CallableIterator(iter) => iter.py_dec_ref_ids(stack),
        HeapData::MapFilter(iter) => iter.py_dec_ref_ids(stack),
        HeapData::Generator(generator) => generator.py_dec_ref_ids(stack),
        HeapData::DirScan(scan) => scan.py_dec_ref_ids(stack),
        HeapData::Itertools(iter) => iter.py_dec_ref_ids(stack),
        HeapData::Csv(csv) => csv.py_dec_ref_ids(stack),
        HeapData::Partial(partial) => partial.py_dec_ref_ids(stack),
        HeapData::GenericAlias(alias) => alias.py_dec_ref_ids(stack),
        HeapData::Union(union) => union.py_dec_ref_ids(stack),
        HeapData::ForwardRef(forward_ref) => forward_ref.py_dec_ref_ids(stack),
        HeapData::TypeAdapter(adapter) => adapter.py_dec_ref_ids(stack),
        HeapData::LruCache(cache) => cache.py_dec_ref_ids(stack),
        HeapData::Module(m) => m.py_dec_ref_ids(stack),
        HeapData::Coroutine(coro) => {
            // Decrement ref count for namespace values that are heap references
            for value in &mut coro.namespace {
                value.py_dec_ref_ids(stack);
            }
            stack.extend(coro.globals);
        }
        HeapData::GatherFuture(gather) => {
            // Decrement ref count for owned item HeapIds (coroutines and
            // external futures are both owned by the gather).
            stack.extend(gather.items.iter().copied());
            // Release per-state heap refs: in-flight slot results plus this
            // gather's own awaiter (if `GatherSlot`, it owns an inc_ref on
            // the outer gather), or the cached result list once the gather
            // has completed successfully. `Pending` and `Failed` carry no
            // heap refs.
            match &mut gather.state {
                GatherState::Awaited(awaited) => {
                    if let Some(id) = awaited.awaiter.heap_ref() {
                        stack.push(id);
                    }
                    for result in awaited.results.iter_mut().flatten() {
                        result.py_dec_ref_ids(stack);
                    }
                }
                GatherState::Completed(value) => value.py_dec_ref_ids(stack),
                GatherState::Pending | GatherState::Failed(_) => {}
            }
        }
        HeapData::ExternalFuture(fut) => {
            // Mirror `for_each_child_id`: a pending sleep's `result` is owned too.
            if let Some(result) = &mut fut.sleep_result {
                result.py_dec_ref_ids(stack);
            }
            match &mut fut.state {
                ExternalFutureState::Resolved(value) => value.py_dec_ref_ids(stack),
                ExternalFutureState::Pending { awaiter: Some(awaiter) } => stack.extend(awaiter.heap_ref()),
                ExternalFutureState::Pending { awaiter: None } | ExternalFutureState::Failed(_) => {}
            }
        }
        HeapData::Task(task) => {
            stack.push(task.coroutine_id);
            stack.extend(task.awaiters.iter().filter_map(Awaiter::heap_ref));
            if let TaskFutureState::Completed(value) = &mut task.state {
                value.py_dec_ref_ids(stack);
            }
        }
        HeapData::WaitFuture(wait) => match &mut wait.state {
            WaitFutureState::Unawaited(unawaited) => {
                unawaited.fs.py_dec_ref_ids(stack);
                if let Some(return_when) = &mut unawaited.return_when {
                    return_when.py_dec_ref_ids(stack);
                }
                stack.extend(unawaited.timer);
            }
            WaitFutureState::Pending(pending) => {
                stack.extend(pending.inputs.iter().copied());
                stack.extend(pending.awaiter.as_ref().and_then(Awaiter::heap_ref));
                stack.extend(pending.timer);
            }
            WaitFutureState::Consumed => {}
        },
        HeapData::DateTime(dt) => {
            // Mirror `for_each_child_id`: when an aware datetime is freed we must
            // also drop the retained tzinfo reference so its refcount is balanced.
            if let Some(tz_id) = dt.tzinfo_ref() {
                stack.push(tz_id);
            }
        }
        HeapData::Time(t) => {
            // Mirror `for_each_child_id`: an aware time owns its tzinfo reference.
            if let Some(tz_id) = t.tzinfo_ref() {
                stack.push(tz_id);
            }
        }
        HeapData::OpenFile(f) => {
            // Kept in sync with `for_each_child_id`: release the file's owned
            // ref on its loaded buffer when the file is freed (e.g. read but
            // never `close()`d).
            f.py_dec_ref_ids(stack);
        }
        // Release the shared subject reference (mirrors `for_each_child_id`).
        HeapData::ReMatch(m) => m.py_dec_ref_ids(stack),
        // Release the owned decimal context references (mirrors `for_each_child_id`).
        HeapData::DecimalSignalDict(dict) => dict.py_dec_ref_ids(stack),
        HeapData::DecimalContextManager(manager) => manager.py_dec_ref_ids(stack),
        // Release the owned `__cause__` / `__context__` references (mirrors `for_each_child_id`).
        HeapData::Exception(exc) => exc.py_dec_ref_ids(stack),
        // other types have no nested heap references
        _ => {}
    }
}

/// Compile-fail soundness tests for [`HeapReader`].
///
/// Gated behind `--cfg heap_reader_compile_fail_tests` so they are only compiled
/// when the integration test harness runs `cargo rustc` with the appropriate flags.
#[cfg(all(
    heap_reader_compile_fail_tests,
    not(any(
        heap_reader_compile_fail_test_mutable_heap_field,
        heap_reader_compile_fail_test_mutable_heap_deref
    ))
))]
#[path = "../../tests/heap_reader_compile_fail_cases/cases.rs"]
mod heap_reader_compile_fail_cases;

/// Valid borrowed-handle usage, kept here to exercise the private production API under Miri.
#[cfg(test)]
#[path = "../../tests/heap_reader/borrowed.rs"]
mod borrowed_tests;

/// Python-payload heap tests; the generic collector is tested in `monty-heap`.
#[cfg(test)]
mod tests {
    use monty_types::ResourceTracker;

    use super::*;
    use crate::{
        types::{List, callable_iterator::CallableIterator},
        value::Value,
    };

    /// Returns whether a heap entry is still allocated at `id`.
    fn is_alive(heap: &Heap, id: HeapId) -> bool {
        heap.entries().iter().any(|(other, _)| other == id)
    }

    #[expect(
        clippy::redundant_closure_for_method_calls,
        reason = "the method path is not general over the reader's brand"
    )]
    fn collect_cycles(heap: &mut Heap) -> usize {
        heap.with_reader(|reader| reader.collect_cycles())
    }

    /// Allocates a self-referencing one-element list: refcount 2 (allocation + self-edge).
    fn alloc_self_cycle(heap: &mut Heap) -> HeapId {
        let id = heap.allocate(HeapData::List(List::new(vec![])));
        heap.inc_ref(id);
        let HeapData::List(list) = heap.get_mut(id) else {
            unreachable!()
        };
        list.extend_owned([Value::Ref(id)]);
        id
    }

    #[test]
    fn empty_tuple_singleton_survives_collection() {
        let mut heap = Heap::new(16);
        heap.inc_ref(EMPTY_TUPLE_ID);
        heap.dec_ref(EMPTY_TUPLE_ID);
        collect_cycles(&mut heap);
        assert!(
            is_alive(&heap, EMPTY_TUPLE_ID),
            "empty tuple singleton must survive collection"
        );
    }

    /// A cycle pending collection when a dump is taken must still be collected after
    /// restore, or it would leak permanently.
    #[test]
    fn pending_purple_cycle_round_trips_through_serde() {
        let mut heap = Heap::new(16);
        let id = alloc_self_cycle(&mut heap);
        heap.dec_ref(id);
        assert_eq!(heap.purple_count(), 1);

        let saved = TrackedHeap {
            heap,
            tracker: ResourceTracker::default(),
        };
        let bytes = minicbor_serde::to_vec(&saved).expect("serialize");
        let mut restored = minicbor_serde::from_slice::<TrackedHeap>(&bytes)
            .expect("deserialize")
            .heap;

        assert_eq!(restored.purple_count(), 1);
        assert_eq!(collect_cycles(&mut restored), 1);
        assert!(!is_alive(&restored, id));
    }

    /// The GC must see BOTH refs a `callable_iterator` owns, with correct
    /// multiplicity: under-tracing here would let a live object be collected.
    #[test]
    fn callable_iterator_traces_callable_and_sentinel() {
        let heap = Heap::new(16);
        let c = heap.allocate(HeapData::List(List::new(vec![])));
        let s = heap.allocate(HeapData::List(List::new(vec![])));

        heap.inc_ref(c);
        heap.inc_ref(s);
        let iter = heap.allocate(HeapData::CallableIterator(CallableIterator::new(
            Value::Ref(c),
            Value::Ref(s),
        )));

        let mut traced = vec![];
        for_each_child_id(heap.get(iter), |id| traced.push(id));
        assert_eq!(traced, vec![c, s], "callable and sentinel are both traced");

        // Multiplicity: when callable IS sentinel, two counted refs point at one
        // object, so the id must be reported twice or trial deletion
        // under-decrements and frees a live object.
        heap.inc_ref(c);
        heap.inc_ref(c);
        let shared = heap.allocate(HeapData::CallableIterator(CallableIterator::new(
            Value::Ref(c),
            Value::Ref(c),
        )));

        let mut dup = vec![];
        for_each_child_id(heap.get(shared), |id| dup.push(id));
        assert_eq!(dup, vec![c, c], "a shared callable/sentinel is traced twice");
    }

    /// End-to-end: a cycle through the callable must be collected and the
    /// non-cycle sentinel released — exercising the mark phase
    /// (`for_each_child_id`) and the free phase (`py_dec_ref_ids`) together.
    #[test]
    fn callable_iterator_cycle_is_collected() {
        let mut heap = Heap::new(16);
        let sentinel = heap.allocate(HeapData::List(List::new(vec![])));
        let list = heap.allocate(HeapData::List(List::new(vec![])));
        heap.inc_ref(list);
        heap.inc_ref(sentinel);
        let iter = heap.allocate(HeapData::CallableIterator(CallableIterator::new(
            Value::Ref(list),
            Value::Ref(sentinel),
        )));

        // Close the cycle: the callable list references the iterator back.
        heap.inc_ref(iter);
        heap.with_reader(|reader| {
            let HeapReadOutput::List(l) = reader.read(list) else {
                unreachable!("just allocated a list")
            };
            let l = l.get_mut(reader);
            l.extend_owned([Value::Ref(iter)]);
        });

        // Drop the allocation refs: {iter, list} is now an unreachable cycle and
        // the sentinel is held only by the iterator.
        heap.dec_ref(list);
        heap.dec_ref(iter);
        heap.dec_ref(sentinel);

        collect_cycles(&mut heap);

        assert!(!is_alive(&heap, iter), "callable_iterator in a cycle must be collected");
        assert!(!is_alive(&heap, list), "the cycle's other node must be collected");
        assert!(
            !is_alive(&heap, sentinel),
            "sentinel held only by the freed iterator must be released"
        );
    }
}
