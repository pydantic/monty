//! Reference-counted, cycle-collected paged arena shared by Monty's sandbox interpreters.
//!
//! A [`Heap`] stores one payload per entry. The payload type implements
//! [`HeapObject`], so the arena, reference counting, the Bacon–Rajan trial-deletion
//! collector and the [`HeapReader`] access discipline are written once and
//! instantiated per language. Nothing here knows what a Python list is.
//!
//! This crate holds the `unsafe` code the interpreters' heap access relies on;
//! read the safety comments in each module before changing anything.

#![expect(
    unsafe_code,
    reason = "Paged arena hands out typed, aliasable views into UnsafeCell entries"
)]

use std::fmt;

use serde::{Serialize, de::DeserializeOwned};

mod access;
mod arena;
mod collect;
mod free_list;
mod stable_heap;

pub use access::{BorrowedHeapRead, BorrowedHeapReadMut, HeapObjectRead, HeapPtr, HeapRead, HeapReadMut, HeapReader};
pub use arena::{Heap, HeapEntries, HeapEntry};
pub use stable_heap::StableHeap;

/// Unique identifier for values stored inside the heap arena.
///
/// The ID does not encode ownership. Local IDs should normally be borrowed or
/// wrapped immediately in the language's reference value; owned fields must
/// document and release their reference through the language's cleanup traits.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
pub struct HeapId(usize);

impl HeapId {
    /// Creates a `HeapId` from a raw index.
    #[inline]
    #[must_use]
    pub const fn from_index(index: usize) -> Self {
        Self(index)
    }

    /// Returns the raw index value.
    #[inline]
    #[must_use]
    pub fn index(self) -> usize {
        self.0
    }
}

/// The payload a [`Heap`] stores: one value per entry, usually an enum over a
/// language's object kinds.
///
/// The child-id callbacks MUST report exactly the same ids: reporting fewer leaks, and
/// reporting more frees an entry still referenced, leaving a dangling `HeapId`.
pub trait HeapObject: Sized + fmt::Debug + Serialize + DeserializeOwned {
    /// Per-heap state beside the entries, such as singleton ids and weak indexes.
    type Extra: Default + fmt::Debug;

    /// The typed read handle [`HeapReader::read`] returns, one variant per payload kind.
    type Read<'a>
    where
        Self: 'a;

    /// Entries present in every new heap, in id order from zero, each owning one
    /// permanent reference, so they are never freed.
    #[must_use]
    fn initial_entries() -> Vec<Self> {
        Vec::new()
    }

    /// Projects the entry at `ptr` into its typed read handle through
    /// [`HeapPtr::project`] or [`HeapPtr::project_boxed`].
    fn read<'a>(ptr: HeapPtr<'a, Self>, id: HeapId, reader: &HeapReader<'a, Self>) -> Self::Read<'a>;

    /// Whether this entry can take part in a reference cycle.
    fn is_gc_tracked(&self) -> bool;

    /// Calls `on_child` with every id this entry owns, once per owned reference.
    fn for_each_child_id(&self, on_child: impl FnMut(HeapId));

    /// Pushes every id this entry owns onto the iterative release stack.
    fn dec_ref_ids(&mut self, stack: &mut Vec<HeapId>);

    /// Runs when the entry at `id` is freed, before its slot can be reused.
    fn on_free(&mut self, extra: &mut Self::Extra, id: HeapId);

    /// Runs for every live entry when a heap is restored from a dump.
    fn on_restore(&mut self, extra: &mut Self::Extra, id: HeapId);
}
