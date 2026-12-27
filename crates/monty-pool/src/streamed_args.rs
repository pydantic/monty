//! The byte budget on streamed calls' arguments.
//!
//! A streamed call reaches the host without suspending the worker, so the
//! suspension count alone lets sandbox code make the host hold
//! `max_suspensions` large argument arenas at once while the worker stays
//! small. This caps their total size from arrival until the host sends a call's
//! result or a new feed starts.

use std::collections::{HashMap, HashSet, hash_map::Entry};

use monty_proto::DEFAULT_MAX_DECODE_BYTES;

/// Argument bytes of the streamed calls whose results the host has not yet sent.
///
/// Sizes are wire bytes, charged per `StreamedCalls` frame, the unit the client
/// decodes. A frame does not say how its bytes divide among its calls, so its
/// whole length stays charged until the host has answered every one of them.
/// The bundled worker sends one call per frame, which makes that exact.
///
/// The host settles futures by call ID alone, so a charge is only sound while
/// nothing else answers under its call's ID. [`Self::holds`] is the check: no
/// suspending call may take the ID of a streamed call or of a deferred one.
#[derive(Debug)]
pub(crate) struct StreamedArgs {
    /// The most bytes that may be held at once.
    limit: usize,
    /// The frame each unanswered call arrived in, as a key of `frames`.
    by_call: HashMap<u32, u64>,
    /// Frames with at least one unanswered call.
    frames: HashMap<u64, Frame>,
    /// Calls the host answered with a future it has not settled, which charge
    /// nothing but keep their IDs from streamed calls.
    deferred: HashSet<u32>,
    /// Key of the next frame; never reused within a session.
    next_frame: u64,
    /// Sum of the `bytes` of `frames`.
    held: usize,
}

/// One charged `StreamedCalls` frame.
#[derive(Debug)]
struct Frame {
    /// The frame's wire length.
    bytes: usize,
    /// Calls from the frame the host has not answered; the charge ends at zero.
    unanswered: usize,
}

/// Why [`StreamedArgs::charge`] refused a frame.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ChargeError {
    /// The frame would take the held bytes past the limit.
    OverLimit,
    /// The frame names a call the host has not answered yet, streamed or
    /// deferred, or names one twice. Call IDs key the host's results, so only a
    /// broken worker repeats one.
    DuplicateCall(u32),
}

impl StreamedArgs {
    /// A budget of `limit` bytes; see [`streamed_args_limit`].
    pub(crate) fn new(limit: usize) -> Self {
        Self {
            limit,
            by_call: HashMap::new(),
            frames: HashMap::new(),
            deferred: HashSet::new(),
            next_frame: 0,
            held: 0,
        }
    }

    /// The configured ceiling, for error messages.
    pub(crate) const fn limit(&self) -> usize {
        self.limit
    }

    /// Charges one frame of `frame_len` bytes carrying the non-empty `call_ids`.
    /// A refused frame leaves the budget unchanged.
    pub(crate) fn charge(&mut self, frame_len: usize, call_ids: &[u32]) -> Result<(), ChargeError> {
        debug_assert!(!call_ids.is_empty(), "a frame with no kept calls holds nothing");
        let frame = self.next_frame;
        for (i, &call_id) in call_ids.iter().enumerate() {
            if self.holds(call_id) {
                self.forget_calls(&call_ids[..i]);
                return Err(ChargeError::DuplicateCall(call_id));
            }
            self.by_call.insert(call_id, frame);
        }
        let Some(held) = self.held.checked_add(frame_len).filter(|&held| held <= self.limit) else {
            self.forget_calls(call_ids);
            return Err(ChargeError::OverLimit);
        };
        self.held = held;
        self.next_frame += 1;
        self.frames.insert(
            frame,
            Frame {
                bytes: frame_len,
                unanswered: call_ids.len(),
            },
        );
        Ok(())
    }

    /// Whether the host still owes a future's result under `call_id`: a
    /// streamed call it has not answered, or a deferred call it has not settled.
    pub(crate) fn holds(&self, call_id: u32) -> bool {
        self.by_call.contains_key(&call_id) || self.deferred.contains(&call_id)
    }

    /// Records that the host answered the suspended call `call_id` with a
    /// future, to settle later. [`Self::holds`] was checked when the call
    /// arrived, so only a raw driver's own request can name a streamed call's ID.
    pub(crate) fn defer(&mut self, call_id: u32) {
        if !self.by_call.contains_key(&call_id) {
            self.deferred.insert(call_id);
        }
    }

    /// Takes back [`Self::defer`], when the request that deferred `call_id`
    /// turns out not to have run.
    pub(crate) fn undefer(&mut self, call_id: u32) {
        self.deferred.remove(&call_id);
    }

    /// Records that a future's result for `call_id` is sent: a deferred call is
    /// settled, and a streamed call's frame is released once that was the
    /// frame's last unanswered call.
    pub(crate) fn release(&mut self, call_id: u32) {
        if self.deferred.remove(&call_id) {
            return;
        }
        let Some(frame) = self.by_call.remove(&call_id) else {
            return;
        };
        if let Entry::Occupied(mut entry) = self.frames.entry(frame) {
            entry.get_mut().unanswered -= 1;
            if entry.get().unanswered == 0 {
                self.held -= entry.remove().bytes;
            }
        }
    }

    /// Releases everything, when a new feed starts or the session is replaced.
    pub(crate) fn clear(&mut self) {
        self.by_call.clear();
        self.frames.clear();
        self.deferred.clear();
        self.held = 0;
    }

    /// Undoes the `by_call` entries a refused frame had added.
    fn forget_calls(&mut self, call_ids: &[u32]) {
        for call_id in call_ids {
            self.by_call.remove(call_id);
        }
    }
}

/// The budget a pool with `max_decode_bytes` gives each session: a quarter of
/// it, so 256 MiB by default, the size of one maximum frame. Decoding never
/// uses more than `DEFAULT_MAX_DECODE_BYTES`, so neither does this.
pub(crate) fn streamed_args_limit(max_decode_bytes: usize) -> usize {
    max_decode_bytes.min(DEFAULT_MAX_DECODE_BYTES) / 4
}

#[cfg(test)]
#[path = "../tests/unit/streamed_args.rs"]
mod tests;
