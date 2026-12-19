//! The resource-tracked buffer that `json.dumps` and pydantic's JSON output are written into.
//!
//! [`jiter::JsonWriter`] writes into any [`JsonBuffer`]. This one grows through
//! a [`VecBuilder`], so every capacity increase is checked against the resource
//! tracker first and an oversized document fails softly at the limit, as it
//! does for a [`StringBuilder`](crate::string_builder::StringBuilder).

use std::ops::{Deref, DerefMut};

use jiter::JsonBuffer;
use monty_types::ResourceTracker;

use crate::{
    exception_private::{RunError, RunResult},
    vec_builder::VecBuilder,
};

/// JSON text under construction by a [`jiter::JsonWriter`].
pub(crate) struct TrackedJson<'t> {
    bytes: VecBuilder<'t, u8>,
    /// Chunks zeroed so far, which paces the clock polls of a long fill.
    fill_chunks: usize,
}

impl<'t> TrackedJson<'t> {
    pub(crate) fn new(tracker: &'t ResourceTracker) -> Self {
        Self {
            bytes: VecBuilder::new(tracker),
            fill_chunks: 0,
        }
    }

    /// The document, once its writer has been finished.
    pub(crate) fn into_string(self) -> String {
        String::from_utf8(self.bytes.into_vec()).expect("a JSON writer is given text and writes text")
    }
}

impl Deref for TrackedJson<'_> {
    type Target = [u8];

    fn deref(&self) -> &[u8] {
        self.bytes.as_slice()
    }
}

impl DerefMut for TrackedJson<'_> {
    fn deref_mut(&mut self) -> &mut [u8] {
        self.bytes.as_mut_slice()
    }
}

/// Bytes zeroed between clock polls, so that the room for a wide indent stays interruptible.
const FILL_CHUNK: usize = 4096;

impl JsonBuffer for TrackedJson<'_> {
    type Error = RunError;

    /// Small, so that a short document does not hold a kilobyte of the memory limit.
    const MIN_LEN: usize = 128;

    fn extend_zeroed(&mut self, len: usize) -> RunResult<()> {
        let start = self.bytes.len();
        self.bytes.reserve(len - start)?;
        let mut remaining = len - start;
        while remaining > 0 {
            if let Err(error) = self.bytes.tracker().check_time_every(self.fill_chunks) {
                self.bytes.truncate(start);
                return Err(error.into());
            }
            self.fill_chunks += 1;
            let take = remaining.min(FILL_CHUNK);
            self.bytes.extend_repeated(0, take)?;
            remaining -= take;
        }
        Ok(())
    }

    fn truncate(&mut self, len: usize) {
        self.bytes.truncate(len);
    }

    fn capacity(&self) -> usize {
        self.bytes.capacity()
    }

    fn make_room(&mut self) -> RunResult<()> {
        self.bytes.extend_repeated(0, Self::ROOM)
    }
}
