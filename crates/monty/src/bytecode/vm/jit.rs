//! VM side of the experimental native loop compiler: entering and leaving native code.
//!
//! See [`crate::jit`] for the design. This is the only code that moves values between the
//! interpreter's boxed [`Value`]s and the scratch array native code works on.

use std::mem;

use smallvec::{SmallVec, smallvec};

use super::VM;
use crate::{
    heap::HeapReadOutput,
    jit::{self, CompiledLoop, FUEL, Observed, SlotRef, Ty},
    value::Value,
};

impl VM<'_> {
    /// Runs the loop at the just-fetched `TryNative` instruction natively when it is hot and its
    /// live values have the compiled types, leaving the frame at the offset native code returned.
    ///
    /// Otherwise does nothing, and the interpreter carries on with the loop's bytecode.
    pub(super) fn try_native(&mut self, index: u16) {
        let code = self.current_frame.code;
        let Some(region) = code.jit_region(index) else { return };
        if !region.is_hot() {
            return;
        }
        // `fetch_u16` has already stepped over the three-byte instruction.
        let header = self.current_frame.ip - 3;
        let compile = || jit::compile(code, header, self.range_state().is_some(), |slot| self.observe(slot));
        let Some(compiled) = region.compiled(compile) else {
            return;
        };

        let mut scratch: SmallVec<[i64; 32]> = smallvec![0; compiled.scratch_len()];
        if !self.fill_scratch(&compiled, &mut scratch) {
            region.guard_failed();
            return;
        }
        let resume = compiled.run(&mut scratch);
        self.apply_scratch(&compiled, &scratch);
        self.current_frame.ip = resume;

        let back_edges = FUEL - scratch[CompiledLoop::FUEL];
        region.exited(back_edges);
        if back_edges >= 16 {
            // Native iterations bypass the dispatch countdown: check the limits right away.
            self.dispatch_countdown = 1;
        }
    }

    /// Reports the unboxed type a loop variable holds now, to specialise a compile.
    fn observe(&self, slot: SlotRef) -> Observed {
        match self.slot_value(slot) {
            Some(Value::Int(_)) => Observed::Typed(Ty::Int),
            Some(Value::Float(_)) => Observed::Typed(Ty::Float),
            Some(Value::Bool(_)) => Observed::Typed(Ty::Bool),
            _ => Observed::Other,
        }
    }

    fn slot_value(&self, slot: SlotRef) -> Option<&Value> {
        match slot {
            SlotRef::Local(slot) => self.stack.get(self.current_frame.stack_base() + usize::from(slot)),
            SlotRef::Global(slot) => self.globals.get(usize::from(slot)),
        }
    }

    /// Returns `(next, step, remaining)` when the top of the operand stack is a `range` iterator.
    fn range_state(&self) -> Option<(i64, i64, i64)> {
        let Some(Value::Ref(id)) = self.stack.last() else {
            return None;
        };
        let HeapReadOutput::RangeIterator(iter) = self.heap.read(*id) else {
            return None;
        };
        let (next, step, remaining) = iter.get(self.heap).native_state();
        Some((next, step, i64::try_from(remaining).ok()?))
    }

    /// Copies the loop's inputs into `scratch`; `false` when a value has an unexpected type.
    fn fill_scratch(&self, compiled: &CompiledLoop, scratch: &mut [i64]) -> bool {
        scratch[CompiledLoop::FUEL] = FUEL;
        for (index, info) in compiled.slots.iter().enumerate() {
            if info.live_in {
                scratch[CompiledLoop::SLOTS + index] = match (self.slot_value(info.slot), info.ty) {
                    (Some(Value::Int(value)), Ty::Int) => *value,
                    (Some(Value::Float(value)), Ty::Float) => value.to_bits().cast_signed(),
                    (Some(Value::Bool(value)), Ty::Bool) => i64::from(*value),
                    _ => return false,
                };
            }
        }
        if compiled.for_range {
            let Some((next, step, remaining)) = self.range_state() else {
                return false;
            };
            scratch[CompiledLoop::ITER_NEXT] = next;
            scratch[CompiledLoop::ITER_STEP] = step;
            scratch[CompiledLoop::ITER_REMAINING] = remaining;
        }
        true
    }

    /// Copies what native code changed back into the frame, the globals and the range iterator.
    fn apply_scratch(&mut self, compiled: &CompiledLoop, scratch: &[i64]) {
        for (index, info) in compiled.slots.iter().enumerate() {
            if info.stored && (info.live_in || scratch[compiled.flag_index(index)] != 0) {
                let word = scratch[CompiledLoop::SLOTS + index];
                let value = match info.ty {
                    Ty::Int => Value::Int(word),
                    Ty::Float => Value::Float(f64::from_bits(word.cast_unsigned())),
                    Ty::Bool => Value::Bool(word != 0),
                };
                let target = match info.slot {
                    SlotRef::Local(slot) => {
                        let index = self.current_frame.stack_base() + usize::from(slot);
                        &mut self.stack[index]
                    }
                    SlotRef::Global(slot) => &mut self.globals[usize::from(slot)],
                };
                let old = mem::replace(target, value);
                old.drop_with(self);
            }
        }
        if compiled.for_range
            && let Some(Value::Ref(id)) = self.stack.last()
            && let HeapReadOutput::RangeIterator(iter) = self.heap.read(*id)
        {
            let remaining = usize::try_from(scratch[CompiledLoop::ITER_REMAINING]).unwrap_or(0);
            iter.get_mut(self.heap)
                .set_native_state(scratch[CompiledLoop::ITER_NEXT], remaining);
        }
    }
}
