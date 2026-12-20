//! Heap entries and the arena that owns them.

use std::{
    cell::{Cell, UnsafeCell},
    fmt,
};

use monty_types::{DEFAULT_GC_INTERVAL, ResourceTracker};

use crate::{HeapId, HeapObject, StableHeap};

/// Color tag used by the trial-deletion cycle collector (Bacon–Rajan, ECOOP 2001).
///
/// Outside of a running collection, every reachable entry is either
/// [`Black`](Self::Black) (live, not part of any suspected cycle) or
/// [`Purple`](Self::Purple) (a candidate cycle root discovered by `dec_ref`).
/// [`Gray`](Self::Gray) and [`White`](Self::White) are transient states used only
/// during a [`HeapReader::collect_cycles`](crate::HeapReader::collect_cycles) call.
///
/// The color is serialized with every [`HeapEntry`]: a snapshot taken with cycles
/// pending must keep its entries enrolled as candidates after restore, or a graph
/// that became garbage just before the snapshot would leak permanently.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, serde::Serialize, serde::Deserialize)]
pub(crate) enum CcColor {
    /// Live and not currently a cycle candidate.
    #[default]
    #[serde(rename = "B")]
    Black,
    /// Visited by `MarkGray`; children's refcounts have been provisionally decremented.
    #[serde(rename = "G")]
    Gray,
    /// Confirmed unreachable by the current collection; `CollectWhite` will free it.
    #[serde(rename = "W")]
    White,
    /// Candidate cycle root, set by `dec_ref` when a GC-tracked entry's refcount
    /// drops to a non-zero value.
    #[serde(rename = "P")]
    Purple,
}

/// A single entry inside the heap arena, storing refcount and payload.
///
/// All fields are interior-mutable so a `&HeapEntry` reached through a branded
/// [`HeapPtr`](crate::HeapPtr) can update them; the collector and `dec_ref` do so
/// through `&mut HeapReader`.
#[derive(Debug, serde::Serialize, serde::Deserialize)]
#[serde(bound(serialize = "D: serde::Serialize", deserialize = "D: serde::de::DeserializeOwned"))]
pub struct HeapEntry<D> {
    #[serde(rename = "R")]
    pub(crate) refcount: Cell<usize>,
    /// Number of live read guards into this entry's data.
    ///
    /// `dec_ref` panics rather than free an entry with readers, and the collector
    /// treats readers as external references, so guard pointers stay valid.
    #[serde(skip)] // always 0 during serde ops
    pub(crate) readers: Cell<usize>,
    #[serde(rename = "D")]
    pub(crate) data: UnsafeHeapData<D>,
    /// Cycle-collector color. See [`CcColor`].
    #[serde(rename = "C")]
    pub(crate) color: Cell<CcColor>,
}

impl<D> HeapEntry<D> {
    /// A fresh entry owning one reference.
    fn new(data: D) -> Self {
        Self {
            refcount: Cell::new(1),
            readers: Cell::new(0),
            data: UnsafeHeapData(UnsafeCell::new(data)),
            color: Cell::new(CcColor::Black),
        }
    }
}

/// This wrapper containing `UnsafeCell` allows data inside a [`HeapEntry`] to be
/// pointed to through the `HeapReader` API.
///
/// The `Heap` / `HeapReader` API never aliases mutable and immutable borrows into
/// heap values: mutable payload access requires `&mut HeapReader` or `&mut Heap`.
pub(crate) struct UnsafeHeapData<D>(pub(crate) UnsafeCell<D>);

impl<D: fmt::Debug> fmt::Debug for UnsafeHeapData<D> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        // SAFETY: (DH) Debug formatting is read-only and never called concurrently
        // with mutation. This matches the safety invariants of the HeapReader API.
        let data = unsafe { &*self.0.get() };
        f.debug_tuple("UnsafeHeapData").field(data).finish()
    }
}

impl<D: serde::Serialize> serde::Serialize for UnsafeHeapData<D> {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        // SAFETY: when heap data is being serialized, there is no mutable borrow
        // possible on any data contents
        D::serialize(unsafe { &*self.0.get() }, serializer)
    }
}

impl<'de, D: serde::Deserialize<'de>> serde::Deserialize<'de> for UnsafeHeapData<D> {
    fn deserialize<De: serde::Deserializer<'de>>(deserializer: De) -> Result<Self, De::Error> {
        Ok(Self(UnsafeCell::new(D::deserialize(deserializer)?)))
    }
}

/// GC interval when the resource tracker sets none: [`DEFAULT_GC_INTERVAL`].
///
/// With `memory-model-checks` it is 1, collecting on every GC-tracked allocation.
const GC_INTERVAL: usize = if cfg!(feature = "memory-model-checks") {
    1
} else {
    DEFAULT_GC_INTERVAL
};

/// Reference-counted arena of payloads of type `D`.
///
/// A free list reuses slots of freed entries, so long-running loops that allocate
/// and free keep memory usage constant.
///
/// Cycle collection uses Bacon–Rajan trial deletion: candidates come from `dec_ref`,
/// so no live roots are enumerated — refcount math itself proves reachability, and
/// values held only on the Rust stack survive through their non-zero refcount.
#[derive(Debug)]
pub struct Heap<D: HeapObject> {
    /// Paged storage for heap entries with integrated free list.
    pub(crate) entries: StableHeap<HeapEntry<D>>,
    /// Number of entries currently flagged [`Purple`](CcColor::Purple).
    ///
    /// An early-out: when zero, `collect_cycles` has no candidates.
    pub(crate) purple_count: usize,
    /// Number of GC-tracked allocations since the last cycle collection.
    ///
    /// A `Cell` so `allocate(&self)` can increment it.
    pub(crate) allocations_since_gc: Cell<u32>,
    /// Suppresses automatic collection; explicit collections still run.
    #[cfg(feature = "test-hooks")]
    pub(crate) gc_disabled: bool,
    /// Number of permanent entries at the start of the arena (`HeapObject::initial_entries`).
    pub(crate) permanent: usize,
    /// Language-specific state beside the entries.
    pub(crate) extra: D::Extra,
}

/// A read-only view of a heap's entries: it serializes and iterates, never allocates.
pub struct HeapEntries<'a, D: HeapObject>(&'a StableHeap<HeapEntry<D>>);

impl<'a, D: HeapObject> HeapEntries<'a, D> {
    /// The live entries with their ids.
    pub fn iter(&self) -> impl Iterator<Item = (HeapId, &'a HeapEntry<D>)> {
        self.0.iter()
    }
}

impl<D: HeapObject> serde::Serialize for HeapEntries<'_, D> {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        self.0.serialize(serializer)
    }
}

impl<D: HeapObject> Heap<D> {
    /// Creates an arena with capacity for `capacity` entries, holding the permanent entries.
    #[must_use]
    pub fn new(capacity: usize) -> Self {
        let initial = D::initial_entries();
        let this = Self {
            entries: StableHeap::with_capacity(capacity.max(initial.len())),
            purple_count: 0,
            allocations_since_gc: Cell::new(0),
            #[cfg(feature = "test-hooks")]
            gc_disabled: false,
            permanent: initial.len(),
            extra: D::Extra::default(),
        };
        // Each permanent entry starts with refcount 1 — that reference *is* the
        // heap-owned one, which keeps it alive without special-case rooting.
        for (index, data) in initial.into_iter().enumerate() {
            let id = this.entries.allocate(HeapEntry::new(data));
            debug_assert_eq!(id, HeapId::from_index(index));
        }
        this
    }

    /// Rebuilds a heap from dumped parts, rebuilding `extra`'s weak state through
    /// [`HeapObject::on_restore`].
    ///
    /// Snapshots are trusted for correctness but must stay memory-safe when invalid:
    /// Gray and White entries would bypass parts of marking on which the collector's
    /// protection of live read guards depends, so they are rejected.
    ///
    /// # Errors
    /// Returns an error when an entry carries a transient collector color.
    pub fn restore(
        mut entries: StableHeap<HeapEntry<D>>,
        purple_count: usize,
        allocations_since_gc: u32,
        mut extra: D::Extra,
    ) -> Result<Self, &'static str> {
        for index in 0..entries.len() {
            let id = HeapId::from_index(index);
            let Some(mut entry) = entries.entry(id) else {
                continue;
            };
            if matches!(entry.color.get(), CcColor::Gray | CcColor::White) {
                return Err("snapshot contains a transient GC color");
            }
            entry.get_mut().data.0.get_mut().on_restore(&mut extra, id);
        }
        Ok(Self {
            entries,
            purple_count,
            allocations_since_gc: Cell::new(allocations_since_gc),
            #[cfg(feature = "test-hooks")]
            gc_disabled: false,
            permanent: D::initial_entries().len(),
            extra,
        })
    }

    /// A read-only view of the entries, for dump serialization.
    ///
    /// The view cannot allocate: an entry added without [`restore`](Self::restore) could
    /// carry a transient GC colour.
    #[must_use]
    pub fn entries(&self) -> HeapEntries<'_, D> {
        HeapEntries(&self.entries)
    }

    /// Number of entries currently flagged as cycle candidates, for dump serialization.
    #[must_use]
    pub fn purple_count(&self) -> usize {
        self.purple_count
    }

    /// Returns the number of GC-tracked allocations since the last cycle collection.
    #[must_use]
    pub fn get_allocations_since_gc(&self) -> u32 {
        self.allocations_since_gc.get()
    }

    /// The language-specific state beside the entries.
    #[must_use]
    pub fn extra(&self) -> &D::Extra {
        &self.extra
    }

    /// Mutably borrows the language-specific state beside the entries.
    pub fn extra_mut(&mut self) -> &mut D::Extra {
        &mut self.extra
    }

    /// The ids of the live entries `keep` accepts, in index order.
    pub fn ids_where(&mut self, keep: impl Fn(&D) -> bool) -> Vec<HeapId> {
        (0..self.entries.len())
            .map(HeapId::from_index)
            .filter(|&id| {
                self.entries
                    .entry(id)
                    .is_some_and(|mut entry| keep(entry.get_mut().data.0.get_mut()))
            })
            .collect()
    }

    /// Number of entries in the heap (including freed slots).
    #[must_use]
    pub fn size(&self) -> usize {
        self.entries.len()
    }

    /// Allocates a new heap entry.
    ///
    /// GC-tracked payloads count towards the collection interval; candidate
    /// enrollment happens later, at `dec_ref` time.
    pub fn allocate(&self, data: D) -> HeapId {
        self.entries.allocate(self.new_entry(data))
    }

    /// Builds the initialized entry shared by typed and untyped allocation.
    pub(crate) fn new_entry(&self, data: D) -> HeapEntry<D> {
        if data.is_gc_tracked() {
            self.allocations_since_gc
                .set(self.allocations_since_gc.get().wrapping_add(1));
        }
        HeapEntry::new(data)
    }

    /// Increments the reference count for an existing heap entry.
    ///
    /// # Panics
    /// Panics if the value ID is invalid or the value has already been freed.
    pub fn inc_ref(&self, id: HeapId) {
        let value = self.entries.get(id);
        value.refcount.update(|r| r + 1);
    }

    /// Returns the payload stored at `id`, without reader bookkeeping.
    ///
    /// # Panics
    /// Panics if the value ID is invalid or the value has already been freed.
    #[must_use]
    pub fn get(&self, id: HeapId) -> &D {
        let data = &self.entries.get(id).data;
        // SAFETY: (DH) mutable payload access needs `&mut HeapReader` or `&mut Heap`,
        // both excluded while this shared heap borrow lives.
        unsafe { &*data.0.get() }
    }

    /// Mutably borrows the payload stored at `id`.
    ///
    /// No read guard can be live: guards are branded by a `HeapReader`, which
    /// holds the heap's only mutable borrow and never exposes it.
    ///
    /// # Panics
    /// Panics if the value ID is invalid or the value has already been freed.
    pub fn get_mut(&mut self, id: HeapId) -> &mut D {
        self.entries
            .entry(id)
            .expect("Heap::get_mut: entry already freed")
            .into_mut()
            .data
            .0
            .get_mut()
    }

    /// Returns the reference count for the heap entry at the given ID.
    ///
    /// # Panics
    /// Panics if the value ID is invalid or the value has already been freed.
    #[must_use]
    #[cfg(feature = "ref-count-return")]
    pub fn get_refcount(&self, id: HeapId) -> usize {
        self.entries.get(id).refcount.get()
    }

    /// Returns the number of live entries, excluding the permanent ones.
    #[must_use]
    #[cfg(feature = "ref-count-return")]
    pub fn entry_count(&self) -> usize {
        self.entries.iter().skip(self.permanent).count()
    }

    /// Whether `id` is one of the permanent entries, which are never freed.
    #[must_use]
    pub fn is_permanent(&self, id: HeapId) -> bool {
        id.index() < self.permanent
    }

    /// Returns whether cycle collection should run: the configured allocation
    /// interval has elapsed *and* at least one candidate is pending.
    ///
    /// Returns false while automatic collection is disabled.
    #[inline]
    pub(crate) fn should_gc(&self, tracker: &ResourceTracker) -> bool {
        #[cfg(feature = "test-hooks")]
        if self.gc_disabled {
            return false;
        }
        if self.purple_count == 0 {
            return false;
        }
        let interval = tracker.gc_interval().unwrap_or(GC_INTERVAL);
        (self.allocations_since_gc.get() as usize) >= interval
    }
}

// With `memory-model-checks` enabled, the heap is torn down explicitly so payload
// bookkeeping (e.g. Python's `Value::Dereferenced`) does not panic at shutdown.
#[cfg(feature = "memory-model-checks")]
impl<D: HeapObject> Drop for Heap<D> {
    fn drop(&mut self) {
        for id in 0..self.entries.len() {
            if let Some(mut entry) = self.entries.entry(HeapId::from_index(id)) {
                entry.get_mut().data.0.get_mut().dec_ref_ids(&mut Vec::new());
                entry.free();
            }
        }
    }
}
