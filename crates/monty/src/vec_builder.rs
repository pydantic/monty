use std::mem::size_of;

use monty_types::{ResourceError, ResourceTracker};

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

    pub(crate) fn with_capacity(capacity: usize, tracker: &'t ResourceTracker) -> Result<Self, ResourceError> {
        tracker.check_allocation(capacity_bytes::<T>(capacity)?)?;
        Ok(Self::from_existing(Vec::with_capacity(capacity), tracker))
    }

    pub(crate) fn len(&self) -> usize {
        self.inner.len()
    }

    pub(crate) fn tracker(&self) -> &'t ResourceTracker {
        self.tracker
    }

    /// Reserves before calling `make_value`, so there is no fallible growth after it returns an item.
    pub(crate) fn push_with<E: From<ResourceError>>(
        &mut self,
        make_value: impl FnOnce() -> Result<T, E>,
    ) -> Result<(), E> {
        self.reserve(1)?;
        self.inner.push(make_value()?);
        Ok(())
    }

    pub(crate) fn as_mut_slice(&mut self) -> &mut [T] {
        &mut self.inner
    }

    pub(crate) fn into_vec(self) -> Vec<T> {
        self.inner
    }

    #[inline]
    fn reserve(&mut self, additional: usize) -> Result<(), ResourceError> {
        if additional <= self.inner.capacity() - self.inner.len() {
            Ok(())
        } else {
            self.grow(additional)
        }
    }

    #[cold]
    #[inline(never)]
    fn grow(&mut self, additional: usize) -> Result<(), ResourceError> {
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
        self.inner.reserve_exact(target - len);
        Ok(())
    }
}

impl<T: Copy> VecBuilder<'_, T> {
    pub(crate) fn extend_from_slice(&mut self, values: &[T]) -> Result<(), ResourceError> {
        self.reserve(values.len())?;
        self.inner.extend_from_slice(values);
        Ok(())
    }

    pub(crate) fn extend_repeated(&mut self, value: T, count: usize) -> Result<(), ResourceError> {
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
