//! Compiled outside `crate::heap` to check the reader's arena is private.

use crate::heap::{Heap, HeapReader};

#[cfg(heap_reader_compile_fail_test_mutable_heap_field)]
fn mutable_heap_field(reader: &mut HeapReader<'_>) {
    let _: &mut Heap = reader.heap;
}

#[cfg(heap_reader_compile_fail_test_mutable_heap_deref)]
fn mutable_heap_deref(reader: &mut HeapReader<'_>) {
    let _: &mut Heap = reader;
}
