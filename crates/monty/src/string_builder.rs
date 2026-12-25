//! Resource-tracked builder for `String` values.
//!
//! `StringBuilder` is the canonical way to build a Python-visible string whose
//! final size is not already bounded by an existing input. Operations that grow
//! a `String` in a loop — padding, tab expansion, repetition, container repr,
//! etc. — must use `StringBuilder` rather than unchecked `String` growth. One
//! large reservation could otherwise jump across both allocator limits before
//! execution reaches another checkpoint.
//!
//! # Allocator checks
//!
//! Each capacity increase is preflighted against allocator-backed usage. The
//! in-progress buffer is itself visible to the allocator, including during
//! nested string builds.
//!
//! # Growth policy
//!
//! Capacity doubles on each growth (matching `Vec`'s policy), so an `n`-byte
//! build incurs `O(log n)` tracker calls rather than `O(n)`. Use
//! [`with_capacity`](StringBuilder::with_capacity) when an upper bound is
//! known up front (e.g. padding to a width) — a single check covers every
//! subsequent push. Use [`new`](StringBuilder::new) when the size is
//! not bounded up front.
//!
//! # Two APIs: direct push and `fmt::Write`
//!
//! Callers that build strings imperatively use [`push`](StringBuilder::push)
//! and [`push_str`](StringBuilder::push_str), which return [`ResourceError`]
//! directly. Callers that need to plug into `fmt::Write`-based machinery
//! (`write!`, `format_args!`, the existing `py_repr_fmt` recursion) use the
//! builder's [`fmt::Write`] impl, which stores any [`ResourceError`] because
//! `fmt::Error` is payload-free. Check [`finish_raw`](StringBuilder::finish_raw)
//! before propagating the formatter's result to recover the original error.

use std::{fmt, iter};

use monty_types::{ResourceError, ResourceTracker};

use crate::{exception_private::RunResult, heap::Heap, value::Value, vec_builder::VecBuilder};

/// Resource-tracked builder for a `String`.
///
/// Growth is preflighted against real allocator usage before reserving.
///
/// Typical use:
///
/// ```ignore
/// let mut builder = StringBuilder::with_capacity(cap, vm.heap.tracker())?;
/// builder.push_str(prefix)?;
/// for _ in 0..pad { builder.push(fill)?; }
/// builder.finish(vm.heap)
/// ```
pub struct StringBuilder<'t, const POLL_ON_GROWTH: bool = false> {
    inner: String,
    tracker: &'t ResourceTracker,
    /// Tracker error captured during a [`fmt::Write`] call. `fmt::Error` is
    /// payload-free, so we stash the real error here and surface it via
    /// [`finish`](Self::finish) or [`finish_raw`](Self::finish_raw). Direct
    /// callers of [`push`](Self::push) / [`push_str`](Self::push_str) never
    /// set this — they receive the [`ResourceError`] in the return value.
    pending_error: Option<ResourceError>,
}

impl<'t> StringBuilder<'t> {
    /// Creates an empty builder with no pre-approved capacity.
    ///
    /// Use when the final size is not bounded up front. Each 2× growth is
    /// checked before the underlying string reserves more capacity.
    pub fn new(tracker: &'t ResourceTracker) -> Self {
        Self::empty(tracker)
    }

    /// Existing capacity is already tracker-accounted; only later growth needs preflight.
    pub fn from_existing(inner: String, tracker: &'t ResourceTracker) -> Self {
        Self {
            inner,
            tracker,
            pending_error: None,
        }
    }

    /// Creates a builder with `capacity` bytes reserved up front.
    ///
    /// Use when the final size is known or bounded (e.g. padding to a given
    /// width). One up-front check covers pushes within `capacity`.
    pub fn with_capacity(capacity: usize, tracker: &'t ResourceTracker) -> Result<Self, ResourceError> {
        tracker.check_allocation(capacity)?;
        check_string_capacity(capacity)?;
        Ok(Self {
            inner: String::with_capacity(capacity),
            tracker,
            pending_error: None,
        })
    }
}

impl<'t> StringBuilder<'t, true> {
    /// Polls time when a large buffer grows. The VM checks short operations
    /// at the dispatch boundary.
    pub(crate) fn polling_on_growth(tracker: &'t ResourceTracker) -> Self {
        Self::empty(tracker)
    }
}

impl<'t, const POLL_ON_GROWTH: bool> StringBuilder<'t, POLL_ON_GROWTH> {
    fn empty(tracker: &'t ResourceTracker) -> Self {
        Self {
            inner: String::new(),
            tracker,
            pending_error: None,
        }
    }

    /// Appends a character after checking any required capacity increase.
    #[inline]
    pub fn push(&mut self, c: char) -> Result<(), ResourceError> {
        self.reserve(c.len_utf8())?;
        self.inner.push(c);
        Ok(())
    }

    /// Appends a string slice after checking any required capacity increase.
    #[inline]
    pub fn push_str(&mut self, s: &str) -> Result<(), ResourceError> {
        self.reserve(s.len())?;
        self.inner.push_str(s);
        Ok(())
    }

    /// Appends string slices under a single capacity check.
    #[inline]
    pub fn push_str_parts<const N: usize>(&mut self, parts: [&str; N]) -> Result<(), ResourceError> {
        let len = parts.iter().fold(0usize, |len, part| len.saturating_add(part.len()));
        self.reserve(len)?;
        for part in parts {
            self.inner.push_str(part);
        }
        Ok(())
    }

    pub(crate) fn as_str(&self) -> &str {
        &self.inner
    }

    pub(crate) fn len(&self) -> usize {
        self.inner.len()
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.inner.is_empty()
    }

    /// Inserts text at a byte boundary after checking any required capacity increase.
    pub(crate) fn insert_str(&mut self, index: usize, text: &str) -> Result<(), ResourceError> {
        self.reserve(text.len())?;
        self.inner.insert_str(index, text);
        Ok(())
    }

    /// Clears the text without releasing its capacity.
    pub(crate) fn clear(&mut self) {
        self.inner.clear();
    }

    /// Appends formatted text, surfacing any resource error immediately.
    pub fn push_fmt(&mut self, args: fmt::Arguments<'_>) -> RunResult<()> {
        self.push_with(|out| Ok(fmt::Write::write_fmt(out, args)?))
    }

    /// Runs a formatter, preferring a tracked allocation error to its `fmt::Error`.
    pub(crate) fn push_with(&mut self, render: impl FnOnce(&mut Self) -> RunResult<()>) -> RunResult<()> {
        let result = render(self);
        if let Some(error) = self.pending_error.take() {
            Err(error.into())
        } else {
            result
        }
        // drop-lint: ignore drop std::result::Result<(), exception_private::RunError> -- TODO: triage
    }

    /// Appends `count` copies of `c`, in chunks with the tracker's clock polled
    /// between them so a wide padding request stays interruptible.
    pub fn push_repeated(&mut self, c: char, count: usize) -> Result<(), ResourceError> {
        let mut remaining = count;
        let mut chunk = 0;
        while remaining > 0 {
            self.tracker.check_time_every(chunk)?;
            chunk += 1;
            let take = remaining.min(FILL_CHUNK);
            self.reserve(take.saturating_mul(c.len_utf8()))?;
            self.inner.extend(iter::repeat_n(c, take));
            remaining -= take;
        }
        Ok(())
    }

    /// Consumes the builder and allocates the resulting string in `heap`.
    ///
    /// If a prior [`fmt::Write`] call captured a tracker error, that error is
    /// returned instead of the partial string.
    pub fn finish(self, heap: &Heap) -> RunResult<Value> {
        Ok(Value::from_str(self.finish_raw()?, heap))
    }

    /// Consumes the builder and returns the raw `String`.
    ///
    /// Like [`finish`](Self::finish), this surfaces a tracker error captured by
    /// `fmt::Write` instead of returning the partial string.
    pub fn finish_raw(self) -> RunResult<String> {
        match self.pending_error {
            Some(e) => Err(e.into()),
            None => Ok(self.inner),
        }
    }

    /// Reserves space for `additional` bytes without appending them.
    #[inline]
    pub(crate) fn reserve(&mut self, additional: usize) -> Result<(), ResourceError> {
        if additional <= self.inner.capacity() - self.inner.len() {
            Ok(())
        } else {
            self.grow(additional)
        }
    }

    #[cold]
    #[inline(never)]
    fn grow(&mut self, additional: usize) -> Result<(), ResourceError> {
        if POLL_ON_GROWTH && self.inner.capacity() >= MIN_TIME_POLL_CAPACITY {
            self.tracker.check_time()?;
        }
        let len = self.inner.len();
        let target = growth_capacity(self.inner.capacity(), len.saturating_add(additional), self.tracker)?;
        self.inner.reserve_exact(target - len);
        Ok(())
    }
}

/// Resource-tracked builder for a `Vec<u8>`: the [`StringBuilder`]
/// counterpart for byte output, with the same preflighted 2× growth.
pub struct BytesBuilder<'t> {
    inner: VecBuilder<'t, u8>,
    fill_chunks: usize,
}

impl<'t> BytesBuilder<'t> {
    pub fn new(tracker: &'t ResourceTracker) -> Self {
        Self::from_existing(Vec::new(), tracker)
    }

    /// Existing capacity is already tracker-accounted; only later growth needs preflight.
    pub fn from_existing(inner: Vec<u8>, tracker: &'t ResourceTracker) -> Self {
        Self {
            inner: VecBuilder::from_existing(inner, tracker),
            fill_chunks: 0,
        }
    }

    /// Creates a builder with `capacity` bytes reserved up front, after one tracker check.
    pub fn with_capacity(capacity: usize, tracker: &'t ResourceTracker) -> RunResult<Self> {
        Ok(Self {
            inner: VecBuilder::with_capacity(capacity, tracker)?,
            fill_chunks: 0,
        })
    }

    /// Appends a byte slice after checking any required capacity increase.
    pub fn push_slice(&mut self, bytes: &[u8]) -> RunResult<()> {
        self.inner.extend_from_slice(bytes)
    }

    /// Appends `count` copies of `byte`, polling the clock across successive fills.
    pub fn push_repeated(&mut self, byte: u8, count: usize) -> RunResult<()> {
        let mut remaining = count;
        while remaining > 0 {
            self.inner.tracker().check_time_every(self.fill_chunks)?;
            let take = remaining.min(FILL_CHUNK);
            self.inner.extend_repeated(byte, take)?;
            self.fill_chunks += 1;
            remaining -= take;
        }
        Ok(())
    }

    /// Returns the number of bytes written.
    pub fn len(&self) -> usize {
        self.inner.len()
    }

    /// Whether no bytes have been written.
    pub fn is_empty(&self) -> bool {
        self.inner.is_empty()
    }

    /// Consumes the builder and returns the bytes.
    pub fn finish(self) -> Vec<u8> {
        self.inner.into_vec()
    }
}

/// Computes the capacity to reserve so the checked and actual growth agree.
fn growth_capacity(capacity: usize, needed: usize, tracker: &ResourceTracker) -> Result<usize, ResourceError> {
    let target = capacity.saturating_mul(2).max(needed).max(8);
    tracker.check_allocation(target - capacity)?;
    check_string_capacity(target)?;
    Ok(target)
}

const MAX_STRING_CAPACITY: usize = isize::MAX as usize;

/// Let short reprs rely on the VM's time checks, even when they allocate.
const MIN_TIME_POLL_CAPACITY: usize = 4096;

/// Fill bytes appended between tracker clock polls by `push_repeated`.
const FILL_CHUNK: usize = 4096;

/// A capacity above `isize::MAX` panics inside the reservation itself, before
/// the allocator can refuse it, so both reservation paths fence it here.
fn check_string_capacity(capacity: usize) -> Result<(), ResourceError> {
    if capacity > MAX_STRING_CAPACITY {
        Err(ResourceError::Memory {
            limit: MAX_STRING_CAPACITY,
            used: capacity,
        })
    } else {
        Ok(())
    }
}

/// `fmt::Write` impl so `write!(builder, ...)` and `format_args!` work
/// against any tracker-protected builder. A tracker rejection is converted
/// into the payload-free [`fmt::Error`] and stashed in `pending_error`;
/// short-circuits subsequent writes after the limit has been hit.
impl<const POLL_ON_GROWTH: bool> fmt::Write for StringBuilder<'_, POLL_ON_GROWTH> {
    #[inline]
    fn write_str(&mut self, s: &str) -> fmt::Result {
        if self.pending_error.is_some() {
            return Err(fmt::Error);
        }
        self.push_str(s).map_err(|e| {
            self.pending_error = Some(e);
            fmt::Error
        })
    }

    #[inline]
    fn write_char(&mut self, c: char) -> fmt::Result {
        if self.pending_error.is_some() {
            return Err(fmt::Error);
        }
        self.push(c).map_err(|e| {
            self.pending_error = Some(e);
            fmt::Error
        })
    }
}
