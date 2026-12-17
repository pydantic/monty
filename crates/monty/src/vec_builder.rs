use std::mem::size_of;

use monty_types::{ResourceError, ResourceTracker};

use crate::{
    exception_private::{ExcType, ExcTypeExt, RunResult},
    resource_checks::try_vec_with_capacity,
};

/// A vector that checks each reservation against the tracker before allocating it.
pub(crate) struct VecBuilder<'t, T> {
    inner: Vec<T>,
    tracker: &'t ResourceTracker,
}

impl<'t, T> VecBuilder<'t, T> {
    pub(crate) fn new(tracker: &'t ResourceTracker) -> Self {
        Self::from_existing(Vec::new(), tracker)
    }

    pub(crate) fn from_existing(inner: Vec<T>, tracker: &'t ResourceTracker) -> Self {
        Self { inner, tracker }
    }

    pub(crate) fn with_capacity(capacity: usize, tracker: &'t ResourceTracker) -> RunResult<Self> {
        tracker.check_allocation(capacity_bytes::<T>(capacity)?)?;
        Ok(Self::from_existing(try_vec_with_capacity(capacity)?, tracker))
    }

    pub(crate) fn len(&self) -> usize {
        self.inner.len()
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.inner.is_empty()
    }

    pub(crate) fn tracker(&self) -> &'t ResourceTracker {
        self.tracker
    }

    /// Reserves before calling `make_value`, so there is no fallible growth after it returns an item.
    pub(crate) fn push_with(&mut self, make_value: impl FnOnce() -> RunResult<T>) -> RunResult<()> {
        self.reserve(1)?;
        self.inner.push(make_value()?);
        Ok(())
    }

    pub(crate) fn as_slice(&self) -> &[T] {
        &self.inner
    }

    pub(crate) fn as_mut_slice(&mut self) -> &mut [T] {
        &mut self.inner
    }

    /// The length the vector can reach without another tracker check.
    pub(crate) fn capacity(&self) -> usize {
        self.inner.capacity()
    }

    pub(crate) fn truncate(&mut self, len: usize) {
        self.inner.truncate(len);
    }

    pub(crate) fn into_vec(self) -> Vec<T> {
        self.inner
    }

    #[inline]
    pub(crate) fn reserve(&mut self, additional: usize) -> RunResult<()> {
        if additional <= self.inner.capacity() - self.inner.len() {
            Ok(())
        } else {
            self.grow(additional)
        }
    }

    #[cold]
    #[inline(never)]
    fn grow(&mut self, additional: usize) -> RunResult<()> {
        let len = self.inner.len();
        let needed = len.checked_add(additional).ok_or_else(capacity_error)?;
        let capacity = self.inner.capacity();
        // Match Vec's minimum nonzero allocation for a small push.
        let minimum = match size_of::<T>() {
            1 => 8,
            2..=1024 => 4,
            _ => 1,
        };
        let target = capacity.saturating_mul(2).max(needed).max(minimum);
        let bytes = capacity_bytes::<T>(target)?;
        self.tracker.check_allocation(bytes - capacity * size_of::<T>())?;
        self.inner
            .try_reserve_exact(target - len)
            .map_err(|_| ExcType::allocation_too_large())
    }
}

impl<T: Copy> VecBuilder<'_, T> {
    pub(crate) fn extend_from_slice(&mut self, values: &[T]) -> RunResult<()> {
        self.reserve(values.len())?;
        self.inner.extend_from_slice(values);
        Ok(())
    }

    pub(crate) fn extend_repeated(&mut self, value: T, count: usize) -> RunResult<()> {
        self.reserve(count)?;
        self.inner.resize(self.inner.len() + count, value);
        Ok(())
    }
}

fn capacity_bytes<T>(capacity: usize) -> Result<usize, ResourceError> {
    let bytes = capacity.saturating_mul(size_of::<T>());
    if bytes > isize::MAX as usize {
        Err(ResourceError::Memory {
            limit: isize::MAX as usize,
            used: bytes,
        })
    } else {
        Ok(bytes)
    }
}

fn capacity_error() -> ResourceError {
    ResourceError::Memory {
        limit: isize::MAX as usize,
        used: usize::MAX,
    }
}
