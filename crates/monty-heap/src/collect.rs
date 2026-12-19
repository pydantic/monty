//! Bacon–Rajan trial-deletion cycle collection.
//!
//! 1. **`MarkRoots`** — one linear pass finds Purple entries, runs `MarkGray` on each
//!    and collects the seeds. Purple entries reached by an earlier seed turn Gray and
//!    are skipped, so each cycle root is seeded once.
//! 2. **`Scan`** — for each seed, decide whether the subtree is alive (refcount or
//!    reader count non-zero: resurrect to Black) or condemned (mark White and recurse).
//! 3. **`CollectWhite`** — free White entries. `MarkGray`/`ScanBlack` already balanced
//!    child refcounts, so children are walked but never `dec_ref`'d.
//!
//! Every phase iterates with an explicit work stack: a 10 000-deep nested cycle must
//! collect without a Rust stack overflow.

#[cfg(feature = "ref-count-return")]
use std::collections::HashSet;

use crate::{Heap, HeapId, HeapObject, HeapPtr, HeapReader, arena::CcColor};

impl<D: HeapObject> Heap<D> {
    /// Phase 3: frees the White entries reachable from `roots`.
    ///
    /// Works in `HeapId` space because freeing a slot pushes to the id-keyed free list.
    fn collect_white(&mut self, roots: Vec<HeapId>) -> usize {
        let mut work_stack = roots;
        let mut freed = 0;
        while let Some(id) = work_stack.pop() {
            let Some(mut entry) = self.entries.entry(id) else {
                // Already freed via another seed's traversal.
                continue;
            };
            let heap_entry = entry.get_mut();
            if heap_entry.color.get() != CcColor::White {
                // Resurrected to Black by `Scan` or never visited.
                continue;
            }
            debug_assert!(
                heap_entry.readers.get() == 0,
                "collect_white: cannot free HeapId({}) with {} active reader(s)",
                id.index(),
                heap_entry.readers.get(),
            );
            let mut value = entry.free();
            let data = value.data.0.get_mut();
            // Clear weak entries before freeing their slots, just as `dec_ref`.
            data.on_free(&mut self.extra, id);
            freed += 1;
            // The pushed child ids feed the walk to White grandchildren; their
            // refcounts are already balanced, so they are not decremented.
            data.dec_ref_ids(&mut work_stack);
        }
        freed
    }
}

/// Implemented on [`HeapReader`] so the work stacks can carry [`HeapPtr`]s: once an
/// entry is reached, every later access is a pointer deref, not a paged lookup.
impl<'a, D: HeapObject> HeapReader<'a, D> {
    /// Implementation of [`HeapReader::collect_cycles`]. After `scan` the `HeapPtr`
    /// work stack is drained, so no branded pointer escapes into Phase 3.
    pub(crate) fn collect_cycles_inner(&mut self) -> usize {
        let mut roots: Vec<HeapId> = Vec::new();
        let mut work_stack: Vec<HeapPtr<'a, D>> = Vec::new();

        // 1. Discover roots by finding Purple entries, marking each subtree Gray.
        //    The linear scan may legitimately meet freed slots.
        for i in 0..self.heap.entries.len() {
            let id = HeapId::from_index(i);
            let ptr = self.read_ptr(id);
            let Some(entry) = ptr.try_entry(self) else {
                continue;
            };
            if entry.color.get() != CcColor::Purple {
                continue;
            }
            if entry.readers.get() > 0 {
                // An entry with active readers cannot be garbage; reset it to Black
                // so it is not a candidate in the next cycle.
                entry.color.set(CcColor::Black);
                continue;
            }
            roots.push(id);
            self.mark_gray(ptr, &mut work_stack);
            debug_assert!(work_stack.is_empty(), "mark_gray must drain its work stack");
        }

        // 2. Scan each root, resurrecting it if alive.
        work_stack.extend(roots.iter().map(|&id| self.read_ptr(id)));
        self.scan(&mut work_stack);
        debug_assert!(work_stack.is_empty(), "scan must drain its work stack");

        // 3. Free the White entries.
        let freed = self.heap.collect_white(roots);

        // No Purple entries remain; restart both gates from a clean baseline.
        self.heap.purple_count = 0;
        self.heap.allocations_since_gc.set(0);
        freed
    }

    /// `MarkGray`: paint `ptr` and its transitive children Gray, decrementing each
    /// child's refcount once per traversal edge, so afterwards every Gray entry's
    /// refcount counts only references from outside the candidate subgraph.
    fn mark_gray(&mut self, mut ptr: HeapPtr<'a, D>, work_stack: &mut Vec<HeapPtr<'a, D>>) {
        ptr.entry(self).color.set(CcColor::Gray);
        loop {
            ptr.data(self).for_each_child_id(|child_id| {
                let child_ptr = self.read_ptr(child_id);
                let entry = child_ptr.entry(self);
                debug_assert!(entry.refcount.get() > 0, "mark_gray: refcount underflow");
                entry.refcount.update(|r| r - 1);
                if entry.color.replace(CcColor::Gray) == CcColor::Gray {
                    // Already marked via another edge
                    return;
                }
                work_stack.push(child_ptr);
            });
            let Some(next_ptr) = work_stack.pop() else {
                break;
            };
            ptr = next_ptr;
        }
    }

    /// `Scan`: each Gray entry is either resurrected via `ScanBlack` (an external
    /// reference or live reader exists) or painted White and its Gray children recursed.
    fn scan(&mut self, work_stack: &mut Vec<HeapPtr<'a, D>>) {
        let mut black_work_stack: Vec<HeapPtr<'a, D>> = Vec::new();
        while let Some(ptr) = work_stack.pop() {
            let entry = ptr.entry(self);
            if entry.color.get() != CcColor::Gray {
                // Already processed via another edge
                continue;
            }
            if entry.refcount.get() == 0 && entry.readers.get() == 0 {
                entry.color.set(CcColor::White);
                ptr.data(self).for_each_child_id(|child_id| {
                    let child_ptr = self.read_ptr(child_id);
                    if child_ptr.entry(self).color.get() == CcColor::Gray {
                        work_stack.push(child_ptr);
                    }
                });
            } else {
                self.mark_black(ptr, &mut black_work_stack);
                debug_assert!(black_work_stack.is_empty());
            }
        }
    }

    /// `ScanBlack`: resurrect a subtree by re-incrementing the refcounts `MarkGray`
    /// decremented.
    ///
    /// Children are incremented once per edge — even if already Black — so multi-edge
    /// graphs balance `MarkGray`'s per-edge decrements; only non-Black children are
    /// descended into, so each entry is processed at most once.
    fn mark_black(&mut self, mut ptr: HeapPtr<'a, D>, work_stack: &mut Vec<HeapPtr<'a, D>>) {
        ptr.entry(self).color.set(CcColor::Black);
        loop {
            ptr.data(self).for_each_child_id(|child_id| {
                let child_ptr = self.read_ptr(child_id);
                let entry = child_ptr.entry(self);
                entry.refcount.update(|r| r + 1);
                if entry.color.replace(CcColor::Black) == CcColor::Black {
                    // Already marked via another edge
                    return;
                }
                work_stack.push(child_ptr);
            });
            let Some(next_ptr) = work_stack.pop() else {
                break;
            };
            ptr = next_ptr;
        }
    }

    /// Returns live entries unreachable from `roots`, excluding the permanent ones.
    ///
    /// Reference-counting tests use this to prove nothing leaked. The walk is
    /// transitive and touches no colors or refcounts, so it cannot perturb the state
    /// under test.
    #[cfg(feature = "ref-count-return")]
    pub fn unreachable_ids(&self, roots: impl IntoIterator<Item = HeapId>) -> Vec<HeapId> {
        let mut seen: HashSet<HeapId> = HashSet::new();
        let mut work_stack: Vec<HeapId> = Vec::new();
        for root in roots {
            if seen.insert(root) {
                work_stack.push(root);
            }
        }

        // `try_entry` keeps the walk total in case a test observes the heap mid-teardown.
        while let Some(id) = work_stack.pop() {
            let ptr = self.read_ptr(id);
            if ptr.try_entry(self).is_none() {
                continue;
            }
            ptr.data(self).for_each_child_id(|child_id| {
                if seen.insert(child_id) {
                    work_stack.push(child_id);
                }
            });
        }

        self.heap
            .entries
            .iter()
            .map(|(id, _)| id)
            .filter(|id| !self.heap.is_permanent(*id) && !seen.contains(id))
            .collect()
    }
}
