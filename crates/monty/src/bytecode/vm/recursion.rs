//! Recursion-depth tracking for the [`VM`].
//!
//! The recursion counter lives on the `VM` (not the heap) because every site
//! that charges depth — non-frozen call frames, container `repr`/`eq`/`cmp`/`hash`,
//! `isinstance`, json encoding — has a `&mut VM` in scope. Two primitives charge
//! a level:
//!
//! - [`VM::recursion_guard`] for lexically-scoped recursion: an RAII guard that
//!   derefs to the VM and releases the level on drop (every path, incl. `?`).
//! - [`VM::incr_recursion`] for reservations that must outlive a lexical scope —
//!   notably the container iterators, which store the [`RecursionToken`] so the
//!   bound is owned by the iterator and a caller cannot forget to charge it.
//!
//! A stored token can't be released through the heap alone (the heap has no path
//! back to the VM counter), so its [`DropWithContext`] impl is bound by
//! [`ContainsVM`] rather than [`ContainsHeap`], and it is cleaned up through the
//! same `defer_drop!` machinery as any other value.

use std::ops::{Deref, DerefMut};

use monty_types::ResourceError;

use super::VM;
use crate::{
    heap::{ContainsHeap, DropWithContext},
    intern::{FunctionId, Interns},
};

/// Bounds implementation-only call cycles without reducing the user's Python recursion budget.
const MAX_FROZEN_FRAME_DEPTH: usize = 1024;

/// Reconstructs the independent implementation-frame budget on restore and task switches.
pub(super) fn frozen_frame_depth(frames: impl Iterator<Item = Option<FunctionId>>, interns: &Interns) -> usize {
    frames
        .filter(|id| id.is_some_and(|id| interns.is_internal_function(id)))
        .count()
}

/// Counts charged frames when restoring a VM or switching tasks.
/// The first frame is the uncharged root; frozen implementation frames never contribute.
pub(super) fn frame_recursion_depth(frames: impl Iterator<Item = Option<FunctionId>>, interns: &Interns) -> usize {
    frames
        .skip(1)
        .filter(|id| id.is_none_or(|id| !interns.is_internal_function(id)))
        .count()
}

impl<'h> VM<'h> {
    /// Reserve one implementation frame until it returns or unwinds.
    pub(super) fn enter_frozen_frame(&mut self) -> Result<(), ResourceError> {
        if self.frozen_frame_depth >= MAX_FROZEN_FRAME_DEPTH {
            Err(ResourceError::Recursion {
                limit: MAX_FROZEN_FRAME_DEPTH,
                depth: self.frozen_frame_depth,
            })
        } else {
            self.frozen_frame_depth += 1;
            Ok(())
        }
    }

    /// Whether the next [`recursion_guard`](Self::recursion_guard) would fail.
    ///
    /// Used by container repr to keep the original recursive formatters until
    /// the limit, then finish the remaining nesting on an explicit stack.
    pub(crate) fn recursion_limit_reached(&self) -> bool {
        self.heap.tracker().check_recursion_depth(self.recursion_depth).is_err()
    }

    /// Enters a lexically-scoped recursive operation, returning a guard that
    /// releases the depth level when dropped.
    ///
    /// The guard derefs to the VM, so recursive calls run through `&mut *guard`:
    ///
    /// ```ignore
    /// let mut guard = vm.recursion_guard()?;
    /// let vm = &mut *guard;
    /// // ... recurse through `vm`; the level is released when `guard` drops ...
    /// ```
    ///
    /// Returns `Err(ResourceError::Recursion)` if the limit would be exceeded.
    pub(crate) fn recursion_guard(&mut self) -> Result<RecursionGuard<'_, 'h>, ResourceError> {
        self.incr_recursion()?;
        Ok(RecursionGuard {
            vm: self,
            native: false,
        })
    }

    /// Also charges a fixed native stack budget, independent of the Python call depth.
    pub(crate) fn recursion_guard_capped(&mut self, limit: usize) -> Result<RecursionGuard<'_, 'h>, ResourceError> {
        if self.capped_recursion_depth >= limit {
            return Err(ResourceError::Recursion {
                limit,
                depth: self.capped_recursion_depth + 1,
            });
        }
        self.incr_recursion()?;
        self.capped_recursion_depth += 1;
        Ok(RecursionGuard { vm: self, native: true })
    }

    /// Reserves one recursion level as a standalone [`RecursionToken`], released
    /// via [`DropWithContext`] rather than tied to a lexical scope.
    ///
    /// Unlike [`recursion_guard`](Self::recursion_guard), the token does not
    /// borrow the VM, so it can be stored (e.g. inside a container iterator) and
    /// released later with `defer_drop!`.
    pub(crate) fn recursion_token(&mut self) -> Result<RecursionToken, ResourceError> {
        self.incr_recursion()?;
        Ok(RecursionToken(()))
    }

    /// Checks the recursion limit against the heap's tracker and increments the
    /// depth counter.
    #[inline]
    pub(crate) fn incr_recursion(&mut self) -> Result<(), ResourceError> {
        self.heap.tracker().check_recursion_depth(self.recursion_depth)?;
        self.recursion_depth += 1;
        Ok(())
    }

    /// Releases one recursion level. Paired with [`incr_recursion`](Self::incr_recursion);
    /// called by the guard/token cleanup and by `pop_frame`.
    #[inline]
    pub(crate) fn decr_recursion(&mut self) {
        debug_assert!(self.recursion_depth > 0, "decr_recursion called when depth is 0");
        self.recursion_depth -= 1;
    }
}

/// RAII guard for a lexically-scoped recursion level (see [`VM::recursion_guard`]).
///
/// Derefs to the [`VM`] so recursive operations run through the guard; the
/// reserved level is released when the guard is dropped on any code path.
pub(crate) struct RecursionGuard<'a, 'h> {
    vm: &'a mut VM<'h>,
    native: bool,
}

impl<'h> Deref for RecursionGuard<'_, 'h> {
    type Target = VM<'h>;
    fn deref(&self) -> &Self::Target {
        self.vm
    }
}

impl DerefMut for RecursionGuard<'_, '_> {
    fn deref_mut(&mut self) -> &mut Self::Target {
        self.vm
    }
}

impl Drop for RecursionGuard<'_, '_> {
    fn drop(&mut self) {
        if self.native {
            self.vm.capped_recursion_depth -= 1;
        }
        self.vm.decr_recursion();
    }
}

/// Hard cap on native Rust call-stack re-entry, enforced by
/// [`VM::enter_run_reentry`] and released by [`RunReentryGuard`]. Much smaller
/// than the 1000-frame Python recursion limit because each level costs a real
/// nested dispatch or call to [`VM::run`], not just a switch of the VM's current frame.
///
/// Tuned conservatively from the smallest native stack observed while fixing
/// recursive callback crashes. A debug monty-datatest worker with an ~2 MiB
/// stack crashed at depth 19 on macOS/arm64; keep this much lower and
/// revalidate on all supported host targets before raising it.
///
/// A hard safety constant, not a Python-visible setting: unlike ordinary
/// recursion depth, it does not go through the tracker and cannot be changed
/// by sandboxed code or test hooks.
// TODO set this value to custom values per-OS/arch
pub(crate) const MAX_RUN_REENTRY_DEPTH: u8 = 12;

impl VM<'_> {
    /// Charges one native re-entry level, counting the remaining budget down
    /// from [`MAX_RUN_REENTRY_DEPTH`]; errors when it's exhausted. Pair with
    /// [`RunReentryGuard::new`] to release the level on every exit path.
    ///
    /// Split into a plain `Result<(), _>` check (unlike
    /// [`recursion_guard`](Self::recursion_guard)'s combined check-and-wrap) so
    /// `evaluate_function` can `if let Err(e) = ...` it and run its own cleanup
    /// (dropping owned arguments) without a `Drop` guard extending `self`'s
    /// borrow across the match. Bypasses the tracker: a fixed safety constant,
    /// not a user-configurable limit.
    #[inline]
    pub(crate) fn enter_run_reentry(&mut self) -> Result<(), ResourceError> {
        if let Some(new_value) = self.run_reentry_depth.checked_sub(1) {
            self.run_reentry_depth = new_value;
            Ok(())
        } else {
            Err(ResourceError::Recursion {
                limit: MAX_RUN_REENTRY_DEPTH as usize,
                depth: MAX_RUN_REENTRY_DEPTH as usize,
            })
        }
    }

    /// Releases one native re-entry level. Paired with
    /// [`enter_run_reentry`](Self::enter_run_reentry); called only by
    /// [`RunReentryGuard`]'s `Drop` impl.
    #[inline]
    pub(crate) fn release_run_reentry(&mut self) {
        debug_assert!(
            self.run_reentry_depth < MAX_RUN_REENTRY_DEPTH,
            "release_run_reentry called when depth is MAX_RUN_REENTRY_DEPTH"
        );
        self.run_reentry_depth += 1;
    }
}

/// RAII guard for one level of native `run()` re-entry, wrapping a level
/// already reserved via [`VM::enter_run_reentry`].
///
/// Derefs to the [`VM`] so the nested `call_function`/`run()` call runs
/// through the guard; the reserved level is released when the guard is
/// dropped on any code path (normal return, `?`, or early return).
///
/// Dropping it also restores `instruction_ip`: the nested run leaves it on the
/// next instruction, and a suspension the outer instruction makes afterwards
/// must report the outer instruction's position.
pub(crate) struct RunReentryGuard<'a, 'h> {
    vm: &'a mut VM<'h>,
    /// The outer instruction's `instruction_ip`, restored on drop.
    instruction_ip: usize,
}

impl<'a, 'h> RunReentryGuard<'a, 'h> {
    /// Wraps a re-entry level already charged by a prior
    /// [`VM::enter_run_reentry`] call.
    pub(crate) fn new(vm: &'a mut VM<'h>) -> Self {
        let instruction_ip = vm.instruction_ip;
        Self { vm, instruction_ip }
    }
}

impl<'h> Deref for RunReentryGuard<'_, 'h> {
    type Target = VM<'h>;
    fn deref(&self) -> &Self::Target {
        self.vm
    }
}

impl DerefMut for RunReentryGuard<'_, '_> {
    fn deref_mut(&mut self) -> &mut Self::Target {
        self.vm
    }
}

impl Drop for RunReentryGuard<'_, '_> {
    fn drop(&mut self) {
        self.vm.instruction_ip = self.instruction_ip;
        self.vm.release_run_reentry();
    }
}

/// Zero-size reservation of one recursion level, returned by [`VM::incr_recursion`].
///
/// Released via [`DropWithContext`] (it cannot reach the VM counter through the heap).
/// Stored by container iterators so the depth bound is owned by the iterator and
/// released on every exit path via `defer_drop!`.
pub(crate) struct RecursionToken(());

/// Accessor for the [`VM`] behind a cleanup context — the VM-capable extension of
/// [`ContainsHeap`](crate::heap::ContainsHeap).
///
/// Implemented by the [`VM`] itself and by wrappers that own a `&mut VM` (the json
/// `Encoder`). A [`DropWithContext`] impl bounds its context `C` by `ContainsVM`
/// (rather than just `ContainsHeap`) when it must reach the VM-side recursion
/// counter — e.g. dropping a [`RecursionToken`] — while a wrapper like the encoder
/// stays borrowable through the same handle. Because `ContainsVM: ContainsHeap`,
/// such a context can still drop plain heap fields via `drop_with(ctx)`.
pub(crate) trait ContainsVM<'h>: ContainsHeap {
    fn vm(&mut self) -> &mut VM<'h>;
}

impl<'h> ContainsVM<'h> for VM<'h> {
    fn vm(&mut self) -> &mut Self {
        self
    }
}

/// A [`RecursionToken`] releases its reserved level through any [`ContainsVM`]
/// context. The `C: ContainsVM<'h>` bound (rather than `ContainsHeap`) is what
/// confines token cleanup to a `VM`/`Encoder` — a bare heap cannot reach the
/// counter — and there is no overlap with the heap-only impls because those are
/// for different `Self` types.
impl<'h, C: ContainsVM<'h>> DropWithContext<C> for RecursionToken {
    fn drop_with(self, ctx: &mut C) {
        ctx.vm().decr_recursion();
        // drop-lint: ignore drop RecursionToken -- decr_recursion releases the token's reserved level.
    }
}
