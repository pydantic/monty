//! Bytes iterators retain either an interned ID or a heap reference.

use crate::{
    bytecode::{CallResult, VM},
    exception_private::RunResult,
    heap::{HeapData, HeapId, HeapItem, HeapObjectRead},
    intern::BytesId,
    types::{PyTrait, Type, TypeRef},
    value::Value,
};

/// Source representation retained by a bytes iterator.
#[derive(Debug, serde::Serialize, serde::Deserialize)]
enum BytesIteratorSource {
    Intern(BytesId),
    Heap(HeapId),
}

/// Iterator yielding integer elements from bytes storage.
#[derive(Debug, serde::Serialize, serde::Deserialize)]
pub(crate) struct BytesIterator {
    source: BytesIteratorSource,
    index: usize,
    #[serde(default)]
    bytearray: bool,
    /// Once the source runs out, later appends must not revive the iterator.
    #[serde(default)]
    exhausted: bool,
}

impl BytesIterator {
    pub(crate) fn py_type(&self) -> Type {
        if self.bytearray {
            Type::ByteArrayIterator
        } else {
            Type::BytesIterator
        }
    }

    /// Allocates an iterator over interned bytes.
    pub(crate) fn from_intern(id: BytesId, vm: &mut VM<'_>) -> Value {
        Self::allocate(BytesIteratorSource::Intern(id), vm)
    }

    /// Allocates an iterator retaining heap bytes.
    pub(crate) fn from_heap(id: HeapId, vm: &mut VM<'_>) -> Value {
        Self::allocate(BytesIteratorSource::Heap(id), vm)
    }

    /// Returns a retained heap source, if the bytes are not interned.
    pub(crate) fn source_id(&self) -> Option<HeapId> {
        match self.source {
            BytesIteratorSource::Intern(_) => None,
            BytesIteratorSource::Heap(id) => Some(id),
        }
    }

    /// Returns the number of bytes not yet yielded.
    pub(crate) fn size_hint(&self, vm: &VM<'_>) -> usize {
        if self.exhausted {
            0
        } else {
            self.as_slice(vm).len().saturating_sub(self.index)
        }
    }

    /// Borrows the source bytes.
    fn as_slice<'a>(&self, vm: &'a VM<'_>) -> &'a [u8] {
        match self.source {
            BytesIteratorSource::Intern(id) => vm.interns.get_bytes(id),
            BytesIteratorSource::Heap(id) => match vm.heap.get(id) {
                HeapData::Bytes(bytes) => bytes.as_slice(),
                HeapData::ByteArray(bytes) => bytes.as_slice(),
                _ => unreachable!("bytes iterator must retain bytes"),
            },
        }
    }

    /// Allocates an iterator and retains a heap source when present.
    fn allocate(source: BytesIteratorSource, vm: &mut VM<'_>) -> Value {
        let source_id = match source {
            BytesIteratorSource::Heap(id) => Some(id),
            BytesIteratorSource::Intern(_) => None,
        };
        let bytearray = source_id.is_some_and(|id| matches!(vm.heap.get(id), HeapData::ByteArray(_)));
        let iterator = Value::allocate(
            Self {
                source,
                index: 0,
                bytearray,
                exhausted: false,
            },
            vm.heap,
        );
        if let Some(source_id) = source_id {
            vm.heap.inc_ref(source_id);
        }
        iterator
    }
}

impl HeapItem for BytesIterator {
    fn py_dec_ref_ids(&mut self, stack: &mut Vec<HeapId>) {
        if let Some(id) = self.source_id() {
            stack.push(id);
        }
    }
}

impl<'h> PyTrait<'h> for HeapObjectRead<'h, BytesIterator> {
    fn py_length_hint(&self, vm: &VM<'h>) -> usize {
        self.get(vm.heap).size_hint(vm)
    }

    fn py_is_iterable(&self, _: &VM<'h>) -> bool {
        true
    }

    fn py_type(&self, vm: &VM<'h>) -> TypeRef {
        self.get(vm.heap).py_type().into()
    }

    fn py_eq_impl(&self, _: &Value, _: &mut VM<'h>) -> RunResult<Option<bool>> {
        Ok(None)
    }

    fn py_iter(&self, vm: &mut VM<'h>) -> RunResult<CallResult> {
        Ok(CallResult::Value(self.clone_value(vm.heap)))
    }

    fn py_next(&mut self, vm: &mut VM<'h>) -> RunResult<Option<CallResult>> {
        let iter = self.get(vm.heap);
        if iter.exhausted {
            return Ok(None);
        }
        if let Some(&byte) = iter.as_slice(vm).get(iter.index) {
            self.get_mut(vm.heap).index += 1;
            Ok(Some(CallResult::Value(Value::Int(i64::from(byte)))))
        } else {
            if iter.bytearray {
                self.get_mut(vm.heap).exhausted = true;
            }
            Ok(None)
        }
    }
}
