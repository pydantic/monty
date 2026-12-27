//! A guard for the methods of this module's classes that CPython calls back into while it compares or prints a
//! nested value.
//!
//! The sandbox chooses how deeply such values nest, and each level costs native stack: a `__repr__` here calls
//! `dict.__repr__`, which calls the next `__repr__`.
//! CPython before 3.14 bounds that by a call count, which says nothing about the stack the calling thread has.
//!
//! `MontyClassProxy` and `MontyNamedTuple` are guarded. `MontyClassTypeProxy` and `ExternalModule` are not: the
//! sandbox exports no attrs for its own classes, so what those two hold was nested by the host.

use std::cell::Cell;

use pyo3::{exceptions::PyRecursionError, prelude::*};

/// The native stack a guarded method needs left over to run, with room for one level of the largest (debug-build)
/// frames and the CPython container code between it and the next guarded method.
const MIN_REMAINING_STACK: usize = 32 * 1024;

/// How many guarded calls may nest where the remaining stack cannot be read.
const MAX_UNMEASURED_DEPTH: u32 = 100;

thread_local! {
    /// Guarded calls in progress on this thread.
    static DEPTH: Cell<u32> = const { Cell::new(0) };
}

/// One guarded call in progress; dropping it leaves the call.
pub(super) struct NativeCall;

impl NativeCall {
    /// Enters a guarded call, raising `RecursionError` when the thread has under [`MIN_REMAINING_STACK`] left.
    ///
    /// `doing` ends the message, as in `while comparing a MontyClassProxy`.
    /// Where the platform does not report the stack, calls nested past [`MAX_UNMEASURED_DEPTH`] are refused.
    pub(super) fn enter(doing: &str) -> PyResult<Self> {
        let depth = DEPTH.get();
        let has_room = match stacker::remaining_stack() {
            Some(remaining) => remaining >= MIN_REMAINING_STACK,
            None => depth < MAX_UNMEASURED_DEPTH,
        };
        if has_room {
            DEPTH.set(depth + 1);
            Ok(Self)
        } else {
            Err(PyRecursionError::new_err(format!(
                "maximum recursion depth exceeded {doing}"
            )))
        }
    }
}

impl Drop for NativeCall {
    fn drop(&mut self) {
        DEPTH.set(DEPTH.get() - 1);
    }
}
