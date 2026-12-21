//! The builtin `zip(*iterables, strict=False)`.

use serde::{Deserialize, Serialize};

use crate::{
    bytecode::VM,
    exception_private::{ExcType, ExcTypeExt, RunError, RunResult},
    heap::{DropGuard, HeapId, HeapReadMut},
    types::{
        Tuple, TupleVec,
        itertools::{ItertoolsIter, step::next_item},
    },
    value::Value,
};

/// Yields one tuple per round and stops at the first source that runs out.
///
/// Exhaustion is not latched, as in CPython: a later `next()` draws from the
/// sources again, starting with the first.
#[derive(Debug, Serialize, Deserialize)]
pub(crate) struct Zip {
    /// The source iterators, already resolved by `py_iter`.
    sources: Vec<Value>,
    /// Whether a source running out before or after the others raises `ValueError`.
    strict: bool,
}

impl Zip {
    /// Takes ownership of the resolved source iterators.
    pub(crate) fn new(sources: Vec<Value>, strict: bool) -> Self {
        Self { sources, strict }
    }

    /// The source iterators, for native code that advances them itself.
    #[cfg(feature = "jit")]
    pub(crate) fn native_sources(&self) -> &[Value] {
        &self.sources
    }

    /// Invokes `on_child` for each heap id this iterator owns (GC trace hook).
    pub(crate) fn for_each_child_id(&self, mut on_child: impl FnMut(HeapId)) {
        for source in &self.sources {
            if let Value::Ref(id) = source {
                on_child(*id);
            }
        }
    }

    /// Releases the refs this iterator owns (mirrors `for_each_child_id`).
    pub(crate) fn py_dec_ref_ids(&mut self, stack: &mut Vec<HeapId>) {
        for source in &mut self.sources {
            source.py_dec_ref_ids(stack);
        }
    }
}

/// Draws one item per source, discarding the partial row when one runs out.
pub(super) fn next<'h>(iter: &HeapReadMut<'h, ItertoolsIter>, vm: &mut VM<'h>) -> RunResult<Option<Value>> {
    let ItertoolsIter::Zip(zip) = iter.get(vm.heap) else {
        unreachable!("dispatched on Kind::Zip")
    };
    let (slots, strict) = (zip.sources.len(), zip.strict);
    if slots == 0 {
        return Ok(None);
    }
    let mut row_guard = DropGuard::new(TupleVec::with_capacity(slots), vm);
    let (row, vm) = row_guard.as_parts_mut();
    for slot in 0..slots {
        if let Some(item) = next_slot(iter, slot, vm)? {
            row.push(item);
        } else {
            return if strict {
                check_lengths(iter, slot, slots, vm).map(|()| None)
            } else {
                Ok(None)
            };
        }
    }
    let (row, vm) = row_guard.into_parts();
    Ok(Some(Tuple::allocate(row, vm.heap)))
}

/// Draws from source `slot`. The source is cloned for the call: `py_next`
/// re-enters the VM, so no borrow of the adaptor can be held across it.
fn next_slot<'h>(iter: &HeapReadMut<'h, ItertoolsIter>, slot: usize, vm: &mut VM<'h>) -> RunResult<Option<Value>> {
    let ItertoolsIter::Zip(zip) = iter.get(vm.heap) else {
        unreachable!("dispatched on Kind::Zip")
    };
    next_item(zip.sources[slot].clone_with_heap(vm.heap), vm)
}

/// The `strict=True` check once source `spent` has run out: a later source that
/// ran out first is shorter, and when the first ran out any other that still
/// yields is longer.
fn check_lengths<'h>(
    iter: &HeapReadMut<'h, ItertoolsIter>,
    spent: usize,
    slots: usize,
    vm: &mut VM<'h>,
) -> RunResult<()> {
    if spent > 0 {
        return Err(length_error(spent, "shorter"));
    }
    for slot in 1..slots {
        if let Some(extra) = next_slot(iter, slot, vm)? {
            extra.drop_with(vm);
            return Err(length_error(slot, "longer"));
        }
    }
    Ok(())
}

/// `zip() argument 3 is shorter than arguments 1-2`, for the source at zero-based `slot`.
fn length_error(slot: usize, relation: &str) -> RunError {
    let others = if slot == 1 {
        "argument 1".to_owned()
    } else {
        format!("arguments 1-{slot}")
    };
    ExcType::value_error(format!("zip() argument {} is {relation} than {others}", slot + 1))
}
