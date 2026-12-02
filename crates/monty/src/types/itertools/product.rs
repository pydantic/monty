//! `itertools.product(*iterables, repeat=1)` — the cartesian product.

use serde::{Deserialize, Serialize};

use crate::{
    bytecode::VM,
    heap::{HeapId, HeapReadMut},
    types::{
        TupleVec, allocate_tuple,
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

    pub(super) fn has_pair_width(&self) -> bool {
        self.indices.len() == 2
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
    let ItertoolsIter::Product(product) = iter.get_mut(vm.heap) else {
        unreachable!("dispatched on Kind::Product")
    };
    if !product.advance() {
        return None;
    }
    let ItertoolsIter::Product(product) = iter.get(vm.heap) else {
        unreachable!("dispatched on Kind::Product")
    };
    let width = product.pools.len();
    let items: TupleVec = product
        .indices
        .iter()
        .enumerate()
        .map(|(k, &i)| product.pools[k % width][i].clone_with_heap(vm.heap))
        .collect();
    Some(allocate_tuple(items, vm.heap))
}

/// Advances a two-wide iterator and clones the selected items from its pools.
/// The caller checks the result width, which counts repeated slots.
pub(super) fn next_pair<'h>(iter: &HeapReadMut<'h, ItertoolsIter>, vm: &mut VM<'h>) -> Option<[Value; 2]> {
    let ItertoolsIter::Product(source) = iter.get_mut(vm.heap) else {
        unreachable!("dispatched on Kind::Product");
    };
    if !source.advance() {
        return None;
    }
    let ItertoolsIter::Product(source) = iter.get(vm.heap) else {
        unreachable!("dispatched on Kind::Product");
    };
    let indices: &[usize; 2] = source.indices.as_slice().try_into().expect("checked result width");
    let width = source.pools.len();
    let [first, second] = *indices;
    Some([
        source.pools[0][first].clone_with_heap(vm.heap),
        // product(pool, repeat=2) draws both items from the same pool.
        source.pools[1 % width][second].clone_with_heap(vm.heap),
    ])
}
