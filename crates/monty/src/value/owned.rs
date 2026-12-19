//! Ownership for resolved scalar views. The view retains the exact storage
//! representation, including the original heap ID, so no second Value is needed.

use std::ops::Deref;
#[cfg(feature = "memory-model-checks")]
use std::{mem, thread};

use super::Value;
use crate::{
    bytecode::VM,
    heap::{ContainsHeap, DropWithContext, HeapReader},
    types::{bytes::PyBytes, long_int::PyInt, str::PyStr},
};

/// Owns the reference represented by a view. Only shared access is exposed:
/// replacing the view would detach the reader from the reference we own.
#[must_use = "transfer the value with into_value or release it with drop_with"]
#[repr(transparent)]
pub(crate) struct Owned<T>(T, #[cfg(feature = "memory-model-checks")] CheckDrop);

// A transferred Value::Ref no longer runs Value's drop check. Keep an
// equivalent check on the owner without storing a second copy of the value.
#[cfg(feature = "memory-model-checks")]
struct CheckDrop;

#[cfg(feature = "memory-model-checks")]
impl Drop for CheckDrop {
    fn drop(&mut self) {
        assert!(
            thread::panicking(),
            "owned view dropped without into_value or drop_with"
        );
    }
}

impl<T> Deref for Owned<T> {
    type Target = T;

    fn deref(&self) -> &T {
        &self.0
    }
}

/// Only views that preserve the input's exact identity can own a reference.
/// Kept in this private module so callers cannot supply arbitrary projections.
pub(crate) trait ValueView<'h>: Sized {
    fn project(value: &Value, vm: &VM<'h>) -> Option<Self>;
    fn restore(self) -> Value;
}

impl Value {
    /// Transfer a value whose type the caller has already established.
    pub(crate) fn into_view<'h, T: ValueView<'h>>(self, vm: &mut VM<'h>) -> Owned<T> {
        match self.try_into_view(vm) {
            Ok(view) => view,
            Err(value) => {
                value.drop_with(vm);
                unreachable!("value does not match the requested view")
            }
        }
    }

    /// Transfer the original reference on success. A mismatch returns it untouched.
    pub(crate) fn try_into_view<'h, T: ValueView<'h>>(self, vm: &VM<'h>) -> Result<Owned<T>, Self> {
        let Some(view) = T::project(&self, vm) else {
            return Err(self);
        };
        // The reader already holds the ID. Transfer the reference without a decref.
        let _ = self.into_ref_id();
        Ok(Owned::new(view))
    }
}

impl<T> Owned<T> {
    fn new(view: T) -> Self {
        Self(
            view,
            #[cfg(feature = "memory-model-checks")]
            CheckDrop,
        )
    }
}

impl<'h, T: ValueView<'h>> Owned<T> {
    /// Releases the reader and transfers the existing reference without an incref.
    pub(crate) fn into_value(self) -> Value {
        #[cfg(feature = "memory-model-checks")]
        mem::forget(self.1);
        self.0.restore()
    }
}

impl<'h, C: ContainsHeap, T: ValueView<'h>> DropWithContext<C> for Owned<T> {
    fn drop_with(self, ctx: &mut C) {
        // Reconstructing the value drops the reader before the final decref.
        self.into_value().drop_with(ctx);
    }
}

impl Owned<PyInt<'_>> {
    pub(crate) fn small(n: i64) -> Self {
        Self::new(PyInt::Small(n))
    }
}

impl<'h> PyInt<'h> {
    /// Keep a reader opened on a borrowed integer and acquire the result's own reference.
    pub(super) fn into_owned(self, heap: &HeapReader<'h>) -> Owned<Self> {
        if let Self::Heap(reader) = &self {
            heap.inc_ref(reader.id());
        }
        Owned::new(self)
    }
}

impl<'h> ValueView<'h> for PyInt<'h> {
    fn project(value: &Value, vm: &VM<'h>) -> Option<Self> {
        Self::from_value(value, vm)
    }

    fn restore(self) -> Value {
        match self {
            Self::Small(n) => Value::Int(n),
            Self::Interned(id) => Value::InternLongInt(id),
            Self::Heap(reader) => Value::Ref(reader.id()),
        }
    }
}

impl<'h> ValueView<'h> for PyStr<'h> {
    fn project(value: &Value, vm: &VM<'h>) -> Option<Self> {
        Self::from_value(value, vm)
    }

    fn restore(self) -> Value {
        match self {
            Self::Inline(text) => Value::InlineString(text),
            Self::Interned(id) => Value::InternString(id),
            Self::Heap(reader) => Value::Ref(reader.id()),
        }
    }
}

impl<'h> ValueView<'h> for PyBytes<'h> {
    fn project(value: &Value, vm: &VM<'h>) -> Option<Self> {
        Self::from_value(value, vm)
    }

    fn restore(self) -> Value {
        match self {
            Self::Interned(id) => Value::InternBytes(id),
            Self::Heap(reader) => Value::Ref(reader.id()),
        }
    }
}
