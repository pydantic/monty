//! While the cursor is live, the frame's instruction offsets can be stale.
//! Keep the saved state private so opcode handlers can only use the current position.

use super::{DispatchState, Opcode, jump_relative};
use crate::value::Value;

/// Bytecode reader for a sequence of instructions in one frame.
///
/// Keep the two offsets and checkpoint countdown local between fast operations.
/// Borrowing the dispatch state exclusively prevents a handler from using the full VM
/// until dropping this guard writes those values back.
pub(super) struct InstructionCursor<'a, 'h> {
    saved: &'a mut DispatchState<'h>,
    bytes: &'h [u8],
    base: usize,
    ip: usize,
    site: usize,
    countdown: u8,
}

impl Drop for InstructionCursor<'_, '_> {
    #[inline]
    fn drop(&mut self) {
        self.saved.frame.ip = self.ip;
        self.saved.instruction_ip = self.site;
        self.saved.countdown = self.countdown;
    }
}

impl<'a, 'h> InstructionCursor<'a, 'h> {
    #[inline]
    pub(super) fn new(saved: &'a mut DispatchState<'h>) -> Self {
        Self {
            bytes: saved.frame.bytecode,
            base: saved.frame.stack_base(),
            ip: saved.frame.ip,
            site: saved.instruction_ip,
            countdown: saved.countdown,
            saved,
        }
    }

    /// Attribute a checkpoint failure to the opcode we are about to read.
    #[inline]
    pub(super) fn checkpoint_due(&mut self) -> bool {
        self.countdown = self.countdown.wrapping_sub(1);
        if self.countdown == 0 {
            self.site = self.ip;
            return true;
        }
        false
    }

    /// Mark the opcode site before decoding any of its operands.
    #[inline]
    pub(super) fn opcode(&mut self) -> Opcode {
        self.site = self.ip;
        Opcode::from_repr(self.byte()).expect("invalid opcode in bytecode")
    }

    #[inline]
    pub(super) fn stack_base(&self) -> usize {
        self.base
    }

    /// Constants are immediate values, so loading one needs no heap access.
    #[inline]
    pub(super) fn constant(&mut self) -> Value {
        let index = self.word();
        self.saved.frame.code.constant(index).copy_immediate()
    }

    #[inline]
    pub(super) fn byte(&mut self) -> u8 {
        let value = self.bytes[self.ip];
        self.ip += 1;
        value
    }

    #[inline]
    pub(super) fn word(&mut self) -> u16 {
        u16::from_le_bytes([self.byte(), self.byte()])
    }

    /// Consumes the relative offset, applying it only for a taken jump.
    #[inline]
    pub(super) fn jump_if(&mut self, taken: bool) {
        if taken {
            let offset = self.word().cast_signed();
            jump_relative!(self.ip, offset);
        } else {
            self.ip += 2;
        }
    }
}
