//! Scoped, typed access to heap entries: the [`HeapReader`] brand, the handles it
//! hands out and the projections that build them.
//!
//! A language crate wraps these handles in newtypes of its own so it can give them
//! inherent methods. Guards are held by value, but the capabilities inside them
//! (`HeapReadMut`, `HeapRead`) must never be exposed by value or by mutable reference:
//! swapping them would detach their pointers from the guards that keep targets alive.

use std::{
    cell::Cell,
    marker::PhantomData,
    mem::size_of,
    ops::Deref,
    ptr::{self, NonNull},
};

use monty_types::ResourceTracker;

use crate::{Heap, HeapEntry, HeapId, HeapObject, arena::CcColor};

/// Branded, scoped access to a [`Heap`]'s entries.
///
/// Handles produced by [`HeapReader::read`] carry the reader's invariant lifetime
/// `'a`, so they can only be dereferenced through this reader; see the safety notes
/// in [`HeapRead::get`] for how their pointers stay valid.
pub struct HeapReader<'a, D: HeapObject> {
    /// Never expose `&mut Heap`: replacing the arena would invalidate live branded handles.
    pub(crate) heap: &'a mut Heap<D>,
    tracker: &'a ResourceTracker,
    /// Makes the lifetime `'a` invariant.
    phantom: PhantomData<fn(&'a ()) -> &'a ()>,
}

impl<D: HeapObject> HeapReader<'_, D> {
    /// The ONLY way to get a `HeapReader`. By only providing an API which takes a closure which
    /// must be satisfied for all `'a`, it's impossible to create other `HeapReader` with the
    /// exact same lifetime `'a`.
    ///
    /// The closure also gets `data` reborrowed for `'a`, so callers (most notably a VM) can
    /// hold borrows whose lifetime matches the reader's brand. The tracker shares that
    /// lifetime without borrowing from the arena.
    pub fn with<R, Data: ?Sized>(
        heap: &mut Heap<D>,
        tracker: &ResourceTracker,
        data: &mut Data,
        f: impl for<'a> FnOnce(&'a mut HeapReader<'a, D>, &'a mut Data) -> R,
    ) -> R {
        f(
            &mut HeapReader {
                heap: &mut *heap,
                tracker,
                phantom: PhantomData,
            },
            data,
        )
    }
}

impl<'a, D: HeapObject> HeapReader<'a, D> {
    /// Decrements the reference count and frees the value (plus children) once it hits zero.
    ///
    /// Uses an iterative work stack instead of recursion so freeing deeply nested
    /// containers cannot overflow the Rust stack (CPython's "trashcan").
    ///
    /// Any GC-tracked entry whose refcount survives the decrement is flagged
    /// [`Purple`](CcColor::Purple) for the next [`Self::collect_cycles`]; freeing a
    /// Purple entry rebalances `purple_count`.
    ///
    /// # Panics
    /// Panics if the value ID is invalid, the value has already been freed, or
    /// the refcount would reach zero while active read guards exist.
    pub fn dec_ref(&mut self, id: HeapId) {
        let mut current_id = id;
        // A fresh Vec is deliberate: it costs nothing unless children are
        // actually pushed, whereas pooling it on the Heap was measured
        // (CodSpeed, PR #536) to add take/restore traffic to every call.
        let mut work_stack = Vec::new();
        loop {
            // Using `HeapPtr` avoids aliasing with live borrows held by read guards.
            let ptr = self.read_ptr(current_id);
            let heap_entry = ptr.entry(self);
            if heap_entry.refcount.get() > 1 {
                heap_entry.refcount.update(|r| r - 1);

                let is_gc_tracked = ptr.data(self).is_gc_tracked();
                if is_gc_tracked && heap_entry.color.get() != CcColor::Purple {
                    // The refcount survived — a newly unreachable cycle could
                    // now be hiding. Flag it as a candidate for the next `collect_cycles`.
                    heap_entry.color.set(CcColor::Purple);
                    self.heap.purple_count += 1;
                }
            } else {
                debug_assert!(
                    !self.heap.is_permanent(current_id),
                    "HeapReader::dec_ref: a permanent entry's heap-owned refcount must never reach zero",
                );
                assert!(
                    heap_entry.readers.get() == 0,
                    "HeapReader::dec_ref: cannot free HeapId({}) with {} active reader(s)",
                    current_id.index(),
                    heap_entry.readers.get(),
                );
                if heap_entry.color.get() == CcColor::Purple {
                    self.heap.purple_count -= 1;
                }
                // It is not possible to free from `HeapPtr` because it is created through
                // a &self borrow on `StableHeap`. This repeated lookup is on the slow path.
                let mut value = self.heap.entries.entry(current_id).expect("already looked up").free();
                let data = value.data.0.get_mut();
                // Clear weak-index entries before the slot becomes available for reuse.
                data.on_free(&mut self.heap.extra, current_id);
                data.dec_ref_ids(&mut work_stack);
            }

            let Some(next_id) = work_stack.pop() else {
                break;
            };
            current_id = next_id;
        }
    }

    /// Checks whether the session is due for automatic cycle collection.
    #[must_use]
    pub fn should_gc(&self) -> bool {
        self.heap.should_gc(self.tracker)
    }

    /// Suppresses automatic collection. Explicit [`Self::collect_cycles`] calls still run.
    #[cfg(feature = "test-hooks")]
    pub fn disable_gc(&mut self) {
        self.heap.gc_disabled = true;
    }

    /// Resumes automatic collection after [`Self::disable_gc`].
    #[cfg(feature = "test-hooks")]
    pub fn enable_gc(&mut self) {
        self.heap.gc_disabled = false;
    }

    /// Runs Bacon–Rajan trial-deletion cycle collection, returning the number of
    /// unreachable entries freed.
    ///
    /// Entries reachable from outside the candidate set — including those held only
    /// on the Rust stack and those with live read guards — survive because their
    /// refcount or reader count stays non-zero, so no root walk is required. See
    /// `collect.rs` for the phases. Callers should check [`Self::should_gc`] first.
    pub fn collect_cycles(&mut self) -> usize {
        if self.heap.purple_count == 0 {
            return 0;
        }
        self.collect_cycles_inner()
    }

    /// Borrows the tracker independently of subsequent heap mutations.
    #[must_use]
    pub fn tracker(&self) -> &'a ResourceTracker {
        self.tracker
    }

    /// Mutably borrows the language-specific state beside the entries.
    pub fn extra_mut(&mut self) -> &mut D::Extra {
        &mut self.heap.extra
    }

    /// Resolves a `HeapId` to a stable, branded [`HeapPtr`] for its entry.
    ///
    /// # Panics
    /// Panics if `id` is out of bounds.
    #[must_use]
    pub fn read_ptr(&self, id: HeapId) -> HeapPtr<'a, D> {
        // SAFETY: [DH] - `HeapPtr` prevents holding reference to freed slots across calls to allocate; it
        // always hands out either live `&HeapEntry` or `None`, never `&Option<HeapEntry>`.
        let slot = unsafe { self.heap.entries.slot_at(id) }.expect("HeapReader::read_ptr - id out of bounds");
        HeapPtr {
            inner: NonNull::from(slot),
            brand: PhantomData,
        }
    }

    /// Indexes into the heap, projecting the live entry into its typed handle.
    ///
    /// # Panics
    /// Panics if `id` is out of bounds or the slot is currently freed.
    #[must_use]
    pub fn read(&self, id: HeapId) -> D::Read<'a> {
        D::read(self.read_ptr(id), id, self)
    }

    /// Allocates `data` and returns its id with a branded pointer to its slot, so the
    /// caller can project the new entry without repeating the lookup.
    pub fn allocate_with_ptr(&self, data: D) -> (HeapId, HeapPtr<'a, D>) {
        let entry = self.heap.new_entry(data);
        let (id, slot) = self.heap.entries.allocate_with_slot(entry);
        let ptr = HeapPtr {
            inner: NonNull::from(slot),
            brand: PhantomData,
        };
        (id, ptr)
    }
}

impl<D: HeapObject> Deref for HeapReader<'_, D> {
    type Target = Heap<D>;

    fn deref(&self) -> &Self::Target {
        self.heap
    }
}

/// Stable, branded pointer to a heap slot's `Option<HeapEntry>`.
///
/// `HeapPtr<'a, D>` carries the invariant lifetime `'a` of the [`HeapReader`] that
/// produced it, so pointers minted by one reader cannot be dereferenced via a reader
/// from a different `HeapReader::with` scope or a different [`Heap`].
///
/// The pointer addresses the *slot's `Option<HeapEntry>`*, which never moves, so it
/// stays well-defined across `dec_ref`-driven frees and slot reuse. The cycle
/// collector uses it to avoid re-indexing paged storage on every access.
#[repr(transparent)]
pub struct HeapPtr<'a, D> {
    inner: NonNull<Option<HeapEntry<D>>>,
    /// Makes `'a` invariant, matching the brand on [`HeapReader`] and [`HeapRead`].
    brand: PhantomData<fn(&'a ()) -> &'a ()>,
}

// Written out rather than derived: deriving would demand `D: Copy`.
impl<D> Clone for HeapPtr<'_, D> {
    fn clone(&self) -> Self {
        *self
    }
}

impl<D> Copy for HeapPtr<'_, D> {}

impl<'a, D: HeapObject> HeapPtr<'a, D> {
    /// Returns the live [`HeapEntry`] this pointer refers to.
    ///
    /// All `HeapEntry` fields are interior-mutable, so callers mutate them through
    /// the returned `&HeapEntry` without ever deriving `&mut` from this
    /// `&self`-derived (Shared provenance) pointer.
    ///
    /// # Panics
    /// Panics if the slot has been freed.
    #[must_use]
    pub fn entry<'r>(self, reader: &'r HeapReader<'a, D>) -> &'r HeapEntry<D> {
        self.try_entry(reader).expect("HeapPtr::entry: slot has been freed")
    }

    /// Returns the [`HeapEntry`] this pointer refers to, or `None` if the slot is
    /// currently freed.
    #[must_use]
    pub fn try_entry<'r>(self, _reader: &'r HeapReader<'a, D>) -> Option<&'r HeapEntry<D>> {
        // SAFETY:
        //  - The invariant `'a` on `_reader` matches this pointer's brand, which is
        //    only settable inside `HeapReader::with`, guaranteeing same-heap origin.
        //  - `StableHeap::slot_at` only returns pointers to initialized slots, so
        //    the `Option<HeapEntry>` behind the pointer is always a valid place.
        //  - The `&HeapReader` borrow excludes any `&mut HeapReader` op that could
        //    free the slot during the returned reference's lifetime.
        unsafe { self.inner.as_ref() }.as_ref()
    }

    /// Returns the entry's payload via the `UnsafeHeapData` interior-mutability boundary.
    ///
    /// # Panics
    /// Panics if the slot has been freed.
    #[must_use]
    pub fn data<'r>(self, reader: &'r HeapReader<'a, D>) -> &'r D {
        let entry = self.entry(reader);
        // SAFETY: `UnsafeCell::get` yields a `SharedReadWrite` pointer; the `&HeapReader`
        // borrow excludes any `&mut HeapReader` operation that could mutate the payload
        // during the returned reference's lifetime.
        unsafe { &*entry.data.0.get() }
    }

    /// Builds the read guard for `field`, a field stored inline in this entry's payload
    /// (obtained by matching on [`data`](Self::data)), taking a reader count that the
    /// guard releases on drop.
    ///
    /// The `&T` only locates the field; the guard's pointer is derived from the entry's
    /// `UnsafeCell` so it keeps `SharedReadWrite` permission for reads and writes.
    ///
    /// # Safety
    /// `field` must be the payload of the variant [`data`](Self::data) currently holds
    /// (or a field of it), never the payload enum itself: the guard can replace what it
    /// points to, which must not change the type of any location another guard reads.
    #[must_use]
    pub unsafe fn project<T>(self, id: HeapId, reader: &HeapReader<'a, D>, field: &T) -> HeapObjectRead<'a, T> {
        let entry = self.entry(reader);
        let base: *mut D = entry.data.0.get();
        let offset = field_offset(base, ptr::from_ref(field).cast::<u8>(), size_of::<T>());
        // SAFETY: The pointer is derived from the UnsafeCell's `*mut` via byte offset,
        // preserving the `SharedReadWrite` permission; the caller guarantees `field` is a
        // variant payload inside this entry, so a `T` at this offset lies within it.
        let value = unsafe { NonNull::new_unchecked(base.byte_add(offset).cast::<T>()) };
        HeapObjectRead::new(id, value, entry)
    }

    /// Like [`project`](Self::project) but for `Box<T>` fields inside the payload.
    ///
    /// The inner pointer is *loaded out of* the box field rather than derived by
    /// dereferencing the box: `boxed.as_ref()` would create a shared `&T` whose
    /// `SharedReadOnly` provenance makes later writes UB, while the loaded pointer
    /// carries the box's own writeable provenance.
    ///
    /// # Safety
    /// As for [`project`](Self::project): `boxed` must be the boxed payload of the variant
    /// [`data`](Self::data) currently holds.
    #[expect(
        clippy::borrowed_box,
        reason = "We intentionally take &Box<T> to signal this is for boxed payload variants; &T would lose that context"
    )]
    #[must_use]
    pub unsafe fn project_boxed<T>(
        self,
        id: HeapId,
        reader: &HeapReader<'a, D>,
        boxed: &Box<T>,
    ) -> HeapObjectRead<'a, T> {
        let entry = self.entry(reader);
        let base: *mut D = entry.data.0.get();
        let offset = field_offset(base, ptr::from_ref(boxed).cast::<u8>(), size_of::<Box<T>>());
        // SAFETY: `offset` locates the live `Box<T>` field within the payload (the caller's
        // contract), and the pointer to it is derived from the `UnsafeCell`'s `*mut`,
        // preserving `SharedReadWrite` permission for the load. `Box<T>` with `T: Sized`
        // is represented as a single non-null pointer, so loading the field as `*mut T`
        // yields the box's data pointer with the provenance it was stored with.
        let value = unsafe { NonNull::new_unchecked(base.byte_add(offset).cast::<*mut T>().read()) };
        HeapObjectRead::new(id, value, entry)
    }
}

/// The byte offset of a `size`-byte field at `field` within the payload at `base`.
///
/// Debug builds check that the field lies inside the payload, as the projections' callers promise.
fn field_offset<D>(base: *mut D, field: *const u8, size: usize) -> usize {
    let base_addr = base.addr();
    let field_addr = field.addr();
    debug_assert!(
        field_addr >= base_addr && field_addr + size <= base_addr + size_of::<D>(),
        "HeapPtr::project: the field is not part of this entry's payload"
    );
    field_addr - base_addr
}

/// A typed read guard for a complete object stored in a specific heap entry.
///
/// Unlike [`HeapRead`], this always represents the complete object, so its
/// [`HeapId`] is available for identity or an owned reference to `self`.
pub struct HeapObjectRead<'a, T: ?Sized> {
    /// Identity of the complete object exposed by `read`.
    id: HeapId,
    /// Mutable capability; never exposed by value or mutable reference.
    read: HeapReadMut<'a, T>,
    /// Owned reader count, keeping this entry alive until the guard is dropped.
    readers: NonNull<Cell<usize>>,
}

impl<T: ?Sized> HeapObjectRead<'_, T> {
    /// Takes a reader count on `entry` for a guard over `value`, which points into it.
    fn new<D>(id: HeapId, value: NonNull<T>, entry: &HeapEntry<D>) -> Self {
        entry.readers.set(entry.readers.get() + 1);
        Self {
            id,
            read: HeapReadMut {
                read: HeapRead {
                    value,
                    borrow: PhantomData,
                },
            },
            readers: NonNull::from(&entry.readers),
        }
    }

    /// Returns the heap entry containing this object.
    #[must_use]
    pub fn id(&self) -> HeapId {
        self.id
    }
}

impl<'a, T: ?Sized> Deref for HeapObjectRead<'a, T> {
    type Target = HeapReadMut<'a, T>;

    fn deref(&self) -> &Self::Target {
        &self.read
    }
}

impl<T: ?Sized> Drop for HeapObjectRead<'_, T> {
    fn drop(&mut self) {
        // SAFETY: the paged storage keeps the counter's address stable, and this
        // owned reader count prevents the entry from being freed before the guard.
        let cell = unsafe { self.readers.as_ref() };
        cell.set(cell.get() - 1);
    }
}

/// A typed, identity-free view protected by a [`HeapReader`].
///
/// Complete heap objects are exposed as [`HeapObjectRead`]; this lower-level
/// handle also covers projected fields and data protected by `protect`.
pub struct HeapRead<'a, T: ?Sized> {
    value: NonNull<T>,
    /// Makes the lifetime `'a` invariant. With the invariant lifetime on `HeapReader`
    /// and the `HeapReader::with` API, this guarantees the handle originated from the
    /// matching reader.
    borrow: PhantomData<fn(&'a T) -> &'a T>,
}

/// Aliasable mutable-access capability, used only through shared references.
///
/// The matching reader serializes payload access. Owners expose no `DerefMut`,
/// extraction or cloning API: replacing this capability could detach its pointer
/// from the source lifetime or reader count held by its owner.
pub struct HeapReadMut<'a, T: ?Sized> {
    read: HeapRead<'a, T>,
}

impl<'a, T: ?Sized> Deref for HeapReadMut<'a, T> {
    type Target = HeapRead<'a, T>;

    fn deref(&self) -> &Self::Target {
        &self.read
    }
}

impl<'a, T: ?Sized> HeapRead<'a, T> {
    /// Borrows the value while both this handle and the reader remain borrowed.
    ///
    /// Borrowing the handle also keeps protected external data and projection sources alive.
    #[must_use]
    pub fn get<'r, D: HeapObject>(&'r self, _: &'r HeapReader<'a, D>) -> &'r T {
        // SAFETY: (DH)
        //  - The HeapReader has an invariant lifetime 'a which guarantees that this HeapRead
        //    came from the heap borrowed by this HeapReader (only one reader has brand 'a).
        //  - Entries live in paged storage whose pages never move.
        //  - The owning HeapObjectRead holds a reader count, so the entry is never freed by
        //    `dec_ref` or `collect_cycles` while the owner is borrowed through this HeapRead.
        //    The collector's `Scan` phase treats `readers > 0` as an external reference.
        //  - The payload type cannot change: `&mut D` needs `&mut Heap`, which the reader
        //    holds and never exposes, and `HeapPtr::project`'s callers promise to project
        //    only variant payloads, whose replacement cannot retype another guard's target.
        //  - For protected external data and projections, borrowing this handle keeps the
        //    source borrow alive instead; their wrappers do not own a reader count.
        //  - The borrow on `HeapReader` excludes mutable payload borrows while the result lives.
        unsafe { self.value.as_ref() }
    }

    /// Casts this handle to a field of type `U` at `offset` within `T`.
    ///
    /// Borrows `self` to keep the source alive; the projection owns no reader count.
    ///
    /// # Safety
    /// A field of type `U` must ALWAYS exist at `offset` within `T` (so `T` cannot be
    /// an enum, union etc).
    #[must_use]
    pub unsafe fn cast_as_member_ref<U>(&self, offset: usize) -> BorrowedHeapRead<'_, 'a, U> {
        BorrowedHeapRead {
            inner: HeapRead {
                // SAFETY: caller guarantees offset points to a valid field of type U within T
                value: unsafe { self.value.byte_add(offset) }.cast(),
                borrow: PhantomData,
            },
            original: PhantomData,
        }
    }
}

impl<'a, T: ?Sized> HeapReadMut<'a, T> {
    /// Exclusively borrows the payload, not the capability; aliases share the reader lock.
    #[must_use]
    pub fn get_mut<'r, D: HeapObject>(&'r self, _: &'r mut HeapReader<'a, D>) -> &'r mut T {
        let mut value = self.read.value;
        // SAFETY: the owner guarantees a writable, live pointee. The mutable reader
        // borrow excludes all other payload access until this reference expires.
        unsafe { value.as_mut() }
    }

    /// Casts this capability to a field of type `U` at `offset` within `T`.
    ///
    /// Borrows the capability's owner; payload exclusivity still comes from the reader.
    ///
    /// # Safety
    /// A field of type `U` must ALWAYS exist at `offset` within `T` (so `T` cannot be
    /// an enum, union etc).
    #[must_use]
    pub unsafe fn cast_as_member_ref_mut<U>(&self, offset: usize) -> BorrowedHeapReadMut<'_, 'a, U> {
        BorrowedHeapReadMut {
            inner: HeapReadMut {
                read: HeapRead {
                    // SAFETY: caller guarantees offset points to a valid field of type U within T
                    value: unsafe { self.read.value.byte_add(offset) }.cast(),
                    borrow: PhantomData,
                },
            },
            original: PhantomData,
        }
    }
}

/// Shared capability whose source borrow stays alive through every payload access.
pub struct BorrowedHeapRead<'original, 'a, U: ?Sized> {
    inner: HeapRead<'a, U>,
    original: PhantomData<&'original U>,
}

impl<'original, 'a, U: ?Sized> BorrowedHeapRead<'original, 'a, U> {
    /// Brands a shared external borrow without granting mutable access to its source.
    pub fn protect<D: HeapObject>(_: &mut HeapReader<'a, D>, value: &'original U) -> Self {
        Self {
            inner: HeapRead {
                value: NonNull::from(value),
                borrow: PhantomData,
            },
            original: PhantomData,
        }
    }
}

impl<'a, U: ?Sized> Deref for BorrowedHeapRead<'_, 'a, U> {
    type Target = HeapRead<'a, U>;

    fn deref(&self) -> &Self::Target {
        &self.inner
    }
}

/// Mutable capability backed by a source borrow, never exposing its inner handle mutably.
pub struct BorrowedHeapReadMut<'original, 'a, U: ?Sized> {
    inner: HeapReadMut<'a, U>,
    original: PhantomData<&'original mut U>,
}

impl<'original, 'a, U: ?Sized> BorrowedHeapReadMut<'original, 'a, U> {
    /// Brands an exclusive external borrow; payload access is serialized by the reader.
    pub fn protect<D: HeapObject>(_: &mut HeapReader<'a, D>, value: &'original mut U) -> Self {
        Self {
            inner: HeapReadMut {
                read: HeapRead {
                    value: NonNull::from(value),
                    borrow: PhantomData,
                },
            },
            original: PhantomData,
        }
    }
}

impl<'a, U: ?Sized> Deref for BorrowedHeapReadMut<'_, 'a, U> {
    type Target = HeapReadMut<'a, U>;

    fn deref(&self) -> &Self::Target {
        &self.inner
    }
}
