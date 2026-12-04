//! What the combinatoric adaptors share.
//!
//! `combinations`, `combinations_with_replacement`, `permutations` and
//! `product` collect their input into pools up front. Each step advances the
//! indices and gathers the selected values into a tuple or the operand stack.

use serde::{Deserialize, Serialize};

use crate::{
    heap::{Heap, HeapId},
    types::{TupleVec, allocate_tuple},
    value::Value,
};

/// Where a combinatoric adaptor is in its run.
///
/// `Fresh` yields the initial indices untouched, as CPython's first pass does;
/// `Running` steps them; `Done` is terminal, and the constructor starts there
/// when there is nothing to yield at all (`r > n`, an empty `product` pool).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub(super) enum Phase {
    Fresh,
    Running,
    Done,
}

/// Clones the selected pool items, for a result tuple or direct unpacking.
pub(super) fn pool_items<'a>(
    pool: &'a [Value],
    indices: &'a [usize],
    heap: &'a Heap,
) -> impl DoubleEndedIterator<Item = Value> + ExactSizeIterator + 'a {
    indices.iter().map(|&i| pool[i].clone_with_heap(heap))
}

/// Builds the result tuple from the pool items at `indices`.
pub(super) fn gather(pool: &[Value], indices: &[usize], heap: &Heap) -> Value {
    let items: TupleVec = pool_items(pool, indices, heap).collect();
    allocate_tuple(items, heap)
}

/// Invokes `on_child` for each heap id the pool owns (GC trace hook).
pub(super) fn pool_child_ids(pool: &[Value], on_child: &mut impl FnMut(HeapId)) {
    for item in pool {
        if let Value::Ref(id) = item {
            on_child(*id);
        }
    }
}

/// Releases the refs the pool owns (mirrors [`pool_child_ids`]).
pub(super) fn pool_dec_ref_ids(pool: &mut [Value], stack: &mut Vec<HeapId>) {
    for item in pool {
        item.py_dec_ref_ids(stack);
    }
}
