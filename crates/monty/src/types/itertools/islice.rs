//! `itertools.islice(iterable, [start,] stop[, step])` — a slice of an iterator.

use serde::{Deserialize, Serialize};

use crate::{
    bytecode::VM,
    defer_drop,
    exception_private::RunResult,
    heap::{DropWithContext, HeapId, HeapReadMut},
    types::itertools::{ItertoolsIter, step::next_source},
    value::Value,
};

/// Yields the items of `source` at positions `start, start+step, …` below `stop`.
///
/// Mirrors CPython's `isliceobject`: skipped items are discarded as they are
/// pulled rather than buffered.
#[derive(Debug, Serialize, Deserialize)]
pub(crate) struct Islice {
    /// The iterator being sliced; `None` once the source or `stop` is reached,
    /// which both latches the adaptor as spent and releases the source.
    source: Option<Value>,
    /// How many items have been pulled from `source` so far.
    consumed: usize,
    /// Position, in source order, of the item to yield next.
    next_index: usize,
    /// Exclusive upper bound, or `None` when `stop` was `None`.
    stop: Option<usize>,
    /// Positions between yields; always at least 1.
    step: usize,
}

impl Islice {
    /// `start` seeds `next_index` so leading items are skipped on the first
    /// step: CPython does not touch the iterator until the first `next()`.
    pub(crate) fn new(source: Value, start: usize, stop: Option<usize>, step: usize) -> Self {
        Self {
            source: Some(source),
            consumed: 0,
            next_index: start,
            stop,
            step,
        }
    }

    /// Invokes `on_child` for each heap id this iterator owns (GC trace hook).
    pub(crate) fn for_each_child_id(&self, mut on_child: impl FnMut(HeapId)) {
        if let Some(Value::Ref(id)) = &self.source {
            on_child(*id);
        }
    }

    /// Releases the ref this iterator owns (mirrors `for_each_child_id`).
    pub(crate) fn py_dec_ref_ids(&mut self, stack: &mut Vec<HeapId>) {
        if let Some(source) = &mut self.source {
            source.py_dec_ref_ids(stack);
        }
    }
}

/// Discards items up to `next_index`, yields the one there, then advances by
/// `step` — the shape of CPython's `islice_next`.
pub(super) fn next<'h>(iter: &HeapReadMut<'h, ItertoolsIter>, vm: &mut VM<'h>) -> RunResult<Option<Value>> {
    let mut steps = 0usize;
    loop {
        // Native loop: the VM's dispatch checkpoint is per-`run()`, so a
        // discarding pass over an infinite source reaches none. Poll the
        // tracker so the time limits still bite (see `VM::run`'s
        // `CHECK_INTERVAL`).
        vm.heap.tracker.check_time_every(steps)?;
        steps += 1;
        let ItertoolsIter::Islice(islice) = iter.get(vm.heap) else {
            unreachable!("dispatched on Kind::Islice")
        };
        // Every read of the state happens here, before `finish` needs the heap
        // mutably. Reaching `stop` spends the adaptor without pulling again, so
        // a bounded slice never over-consumes its source; a spent adaptor has
        // no source left to pull from at all.
        let reached_stop = islice.stop.is_some_and(|stop| islice.consumed >= stop);
        let skipping = islice.consumed < islice.next_index;
        let legacy = vm.interns.legacy_iterator_mode.is_some();
        let source = if reached_stop && (legacy || !skipping) {
            None
        } else {
            islice.source.as_ref().map(|source| source.clone_with_heap(vm.heap))
        };

        let Some(source) = source else {
            finish(iter, vm);
            return Ok(None);
        };
        defer_drop!(source, vm);

        let item = match next_source(source, vm) {
            Ok(Some(item)) => item,
            result => {
                if !legacy || result.is_ok() {
                    finish(iter, vm);
                }
                return result;
            }
        };

        let ItertoolsIter::Islice(islice) = iter.get_mut(vm.heap) else {
            unreachable!("dispatched on Kind::Islice")
        };
        islice.consumed += 1;
        if skipping {
            // Not at `next_index` yet — discard and try again.
            item.drop_with(vm);
            continue;
        }
        // `step` can push `next_index` past `stop`; the bound check above
        // handles that on the following call, so saturating is enough here.
        let target = islice.next_index.saturating_add(islice.step);
        islice.next_index = if legacy {
            target
        } else {
            target.min(islice.stop.unwrap_or(usize::MAX))
        };
        return Ok(Some(item));
    }
}

/// Releases the source, which both latches the adaptor as spent — neither
/// `stop` nor an exhausted source drives it again — and lets whatever the
/// source holds be reclaimed now rather than at destruction.
///
/// Idempotent, so the two exits in `next` can share it.
fn finish<'h>(iter: &HeapReadMut<'h, ItertoolsIter>, vm: &mut VM<'h>) {
    let ItertoolsIter::Islice(islice) = iter.get_mut(vm.heap) else {
        unreachable!("dispatched on Kind::Islice")
    };
    islice.source.take().drop_with(vm);
}
