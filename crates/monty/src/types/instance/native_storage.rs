//! Payloads contributed by native bases of Python-defined classes.
//!
//! The same reference visitor serves copying, cycle collection, and teardown.
//! A new variant must report every heap reference its payload owns.

use crate::{
    heap::{Heap, HeapId},
    types::Type,
};

/// One variant per native instance layout.
#[derive(Default, Debug, serde::Serialize, serde::Deserialize)]
pub(super) enum NativeStorage {
    /// An ordinary Python instance with no native payload.
    #[default]
    Object,
}

impl NativeStorage {
    /// Omits the payload field from plain instance dumps.
    pub(super) fn is_object(&self) -> bool {
        matches!(self, Self::Object)
    }

    /// Identifies the layout that must be preserved on `__class__` assignment.
    pub(super) fn native_type(&self) -> Type {
        match self {
            Self::Object => Type::Object,
        }
    }

    /// Visits every owned heap reference once per occurrence.
    pub(super) fn visit_children(&self, _visit: impl FnMut(HeapId)) {
        match self {
            Self::Object => {}
        }
    }

    /// Takes a new counted reference to each child for the copied payload.
    pub(super) fn clone_with_heap(&self, heap: &Heap) -> Self {
        self.visit_children(|id| heap.inc_ref(id));
        match self {
            Self::Object => Self::Object,
        }
    }
}
