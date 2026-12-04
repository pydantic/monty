//! `itertools.product(*iterables, repeat=1)` — the cartesian product.

use serde::{Deserialize, Serialize};

use crate::{
    bytecode::VM,
    heap::{Heap, HeapId, HeapReadMut},
    types::{
        TupleVec, allocate_tuple,
        iter::UnpackStep,
        itertools::{
            ItertoolsIter,
            combinatoric::{Phase, pool_child_ids, pool_dec_ref_ids},
        },
    },
    value::Value,
};

/// Yields one tuple per element of the product, rightmost slot fastest.
///
/// `repeat` is applied by indexing rather than by copying the pools: result
/// slot `k` reads `pools[k % pools.len()]`, so `product('ab', repeat=10**6)`
/// costs its index vector and nothing more up front. CPython shares the pool
/// tuples between slots for the same reason.
#[derive(Debug, Serialize, Deserialize)]
pub(crate) struct Product {
    /// The argument iterables, each collected up front.
    pools: Vec<Vec<Value>>,
    /// One position per result slot — `pools.len() * repeat` of them; empty
    /// once `Done` from the start.
    indices: Vec<usize>,
    phase: Phase,
}

impl Product {
    /// Takes the collected pools and the result width `call_product` checked.
    ///
    /// `slots` is `pools.len() * repeat`, passed in rather than recomputed
    /// here: the caller is where that product is proved to be in range, and a
    /// second multiplication would be a second chance to overflow.
    pub(crate) fn new(pools: Vec<Vec<Value>>, slots: usize) -> Self {
        debug_assert!(
            slots == 0 || slots >= pools.len(),
            "slots must be a whole number of rounds"
        );
        // An empty pool empties the product — unless there are no slots, in
        // which case the single empty tuple is still yielded.
        let (indices, phase) = if slots > 0 && pools.iter().any(Vec::is_empty) {
            (Vec::new(), Phase::Done)
        } else {
            (vec![0; slots], Phase::Fresh)
        };
        Self { pools, indices, phase }
    }

    /// Invokes `on_child` for each heap id this iterator owns (GC trace hook).
    pub(crate) fn for_each_child_id(&self, mut on_child: impl FnMut(HeapId)) {
        for pool in &self.pools {
            pool_child_ids(pool, &mut on_child);
        }
    }

    /// Releases the refs this iterator owns (mirrors `for_each_child_id`).
    pub(crate) fn py_dec_ref_ids(&mut self, stack: &mut Vec<HeapId>) {
        for pool in &mut self.pools {
            pool_dec_ref_ids(pool, stack);
        }
    }

    pub(super) fn result_width(&self) -> usize {
        self.indices.len()
    }

    fn items<'a>(&'a self, heap: &'a Heap) -> impl DoubleEndedIterator<Item = Value> + ExactSizeIterator + 'a {
        let width = self.pools.len();
        self.indices
            .iter()
            .enumerate()
            .map(move |(k, &i)| self.pools[k % width][i].clone_with_heap(heap))
    }

    /// Moves `indices` to the next element, or reports that there is none.
    ///
    /// An odometer: the rightmost slot steps, and one that wraps carries into
    /// the slot to its left. Every slot wrapping at once is the end, which for
    /// no slots at all comes straight after the initial empty tuple.
    fn advance(&mut self) -> bool {
        match self.phase {
            Phase::Done => false,
            Phase::Fresh => {
                self.phase = Phase::Running;
                true
            }
            Phase::Running => {
                let width = self.pools.len();
                for (k, index) in self.indices.iter_mut().enumerate().rev() {
                    *index += 1;
                    if *index == self.pools[k % width].len() {
                        *index = 0;
                    } else {
                        return true;
                    }
                }
                self.phase = Phase::Done;
                false
            }
        }
    }
}

/// Steps the indices and gathers one item per slot from its pool.
pub(super) fn next<'h>(iter: &HeapReadMut<'h, ItertoolsIter>, vm: &mut VM<'h>) -> Option<Value> {
    if !advance(iter, vm) {
        return None;
    }
    let ItertoolsIter::Product(product) = iter.get(vm.heap) else {
        unreachable!("dispatched on Kind::Product")
    };
    let items: TupleVec = product.items(vm.heap).collect();
    Some(allocate_tuple(items, vm.heap))
}

/// Pushes the next item's values in reverse order after the caller has checked the result width.
pub(super) fn next_unpacked<'h>(iter: &HeapReadMut<'h, ItertoolsIter>, vm: &mut VM<'h>) -> UnpackStep {
    if !advance(iter, vm) {
        return UnpackStep::Exhausted;
    }
    let ItertoolsIter::Product(source) = iter.get(vm.heap) else {
        unreachable!("dispatched on Kind::Product")
    };
    vm.stack.extend(source.items(vm.heap).rev());
    UnpackStep::Yielded
}

fn advance<'h>(iter: &HeapReadMut<'h, ItertoolsIter>, vm: &mut VM<'h>) -> bool {
    let ItertoolsIter::Product(source) = iter.get_mut(vm.heap) else {
        unreachable!("dispatched on Kind::Product")
    };
    source.advance()
}
