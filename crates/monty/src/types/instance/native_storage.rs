//! Payloads contributed by native bases of Python-defined classes.
//!
//! The same reference visitor serves copying, cycle collection, and teardown.
//! A new variant must report every heap reference its payload owns.

use crate::{
    heap::{Heap, HeapId},
    types::{Type, long_int::StoredInt},
};

/// One variant per native instance layout.
#[derive(Default, Debug, serde::Serialize, serde::Deserialize)]
pub(super) enum NativeStorage {
    /// An ordinary Python instance with no native payload.
    #[default]
    Object,
    // StoredInt carries the existing integer tags in snapshots.
    #[serde(untagged)]
    Int(StoredInt),
}

const _: () = assert!(size_of::<NativeStorage>() == 9);

impl NativeStorage {
    /// Omits the payload field from plain instance dumps.
    pub(super) fn is_object(&self) -> bool {
        matches!(self, Self::Object)
    }

    /// Identifies the layout that must be preserved on `__class__` assignment.
    pub(super) fn native_type(&self) -> Type {
        match self {
            Self::Object => Type::Object,
            Self::Int(_) => Type::Int,
        }
    }

    /// Visits every owned heap reference once per occurrence.
    pub(super) fn visit_children(&self, mut visit: impl FnMut(HeapId)) {
        match self {
            Self::Object => {}
            Self::Int(value) => {
                if let Some(id) = value.heap_id() {
                    visit(id);
                }
            }
        }
    }

    /// Takes a new counted reference to each child for the copied payload.
    pub(super) fn clone_with_heap(&self, heap: &Heap) -> Self {
        self.visit_children(|id| heap.inc_ref(id));
        match self {
            Self::Object => Self::Object,
            Self::Int(value) => Self::Int(value.clone()),
        }
    }

    /// Borrows the payload of an instance whose native base is `int`.
    pub(super) fn as_int(&self) -> Option<&StoredInt> {
        match self {
            Self::Object => None,
            Self::Int(value) => Some(value),
        }
    }
}
