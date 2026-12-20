//! VM side of the experimental native compiler: entering and leaving native code.
//!
//! See [`crate::jit`] for the design. This is the only code that moves values between the
//! interpreter's boxed [`Value`]s and the scratch array native code works on.

#![expect(unsafe_code)]

use std::{mem, ptr};

use monty_types::{BuiltinsFunctions, ResourceError, ResourceTracker};
use smallvec::{SmallVec, smallvec};

use super::VM;
use crate::{
    builtins::Builtins,
    heap::{HeapData, HeapId, HeapReadOutput},
    intern::FunctionId,
    jit::{
        self, Compiled, FUEL, Iterating, Kind, MAX_NATIVE_DEPTH, Materialize, Observed, POLL_INTERVAL, Query, Region,
        Request, SlotKind, SlotRef, Ty, type_tag,
    },
    types::{HeapStr, Range, RangeIterator, Tuple, Type, sequence::SequenceItems, tuple::TupleVec},
    value::Value,
};

impl VM<'_> {
    /// Runs the loop at the just-fetched `TryNative` instruction natively when it is hot and its
    /// live values pass the compiled code's guards, leaving the frame where native code left.
    ///
    /// Otherwise does nothing, and the interpreter carries on with the bytecode.
    #[inline]
    pub(super) fn try_native(&mut self, index: u16) {
        if let Some(region) = self.current_frame.code.jit_region(index)
            && region.is_hot()
        {
            // `fetch_u16` has already stepped over the three-byte instruction.
            let header = self.current_frame.ip - 3;
            self.run_native(region, header, Kind::Loop);
        }
    }

    /// Runs the function whose frame was just pushed natively when it is hot and its arguments
    /// pass the guards, leaving the frame at a `ReturnValue` with the result on the stack.
    #[inline]
    pub(super) fn try_native_call(&mut self, function: FunctionId) {
        if let Some(region) = self.current_frame.code.jit_entry()
            && region.is_hot()
        {
            self.run_native(region, 0, Kind::Function(function));
        }
    }

    /// Compiles `region` if it has no native code yet, then runs it if its guards pass.
    ///
    /// Kept out of line: its scratch buffer would otherwise enlarge the dispatch loop's frame.
    #[inline(never)]
    fn run_native(&mut self, region: &Region, header: usize, kind: Kind) {
        let code = self.current_frame.code;
        if region.probing() {
            if !jit::worth_compiling(code, header, kind) {
                region.disable();
            }
            return;
        }
        let compile = || {
            jit::compile(&Request {
                code,
                header,
                kind,
                interns: self.interns,
                iterator: self.iterator_state().0,
                observe: &|query| self.observe(query),
            })
        };
        let Some(compiled) = region.compiled(compile) else {
            return;
        };

        let mut scratch: SmallVec<[i64; 64]> = smallvec![0; compiled.scratch_len()];
        if !self.fill_scratch(&compiled, &mut scratch) {
            region.guard_failed();
            return;
        }
        let exit = compiled.run(&mut scratch);
        self.apply_scratch(&compiled, exit, &scratch);
        self.current_frame.ip = compiled.exits[exit].resume;

        let back_edges = FUEL - scratch[Compiled::FUEL];
        let productive = if compiled.function_entry {
            exit != Compiled::BAIL_EXIT
        } else {
            back_edges > 0
        };
        region.exited(productive);
        if back_edges >= 16 || scratch[Compiled::POLL_FUEL] != POLL_INTERVAL {
            // Native work bypasses the dispatch countdown: check the limits right away.
            self.dispatch_countdown = 1;
        }
    }

    /// Reports what a variable holds now, to specialise a compile.
    fn observe(&self, query: Query) -> Observed {
        match query {
            Query::Slot(slot) => match self.slot_value(slot) {
                Some(Value::Int(_)) => Observed::Typed(Ty::Int),
                Some(Value::Float(_)) => Observed::Typed(Ty::Float),
                Some(Value::Bool(_)) => Observed::Typed(Ty::Bool),
                Some(Value::None) => Observed::Typed(Ty::None),
                Some(value) if self.ascii_str(value).is_some() => Observed::Typed(Ty::Str),
                Some(Value::Ref(id)) => match (self.heap.get(*id), self.sequence_items(*id)) {
                    (HeapData::Dict(dict), _) => Observed::Dict(dict.first_value().and_then(value_type)),
                    (_, Some(items)) => Observed::Sequence(items.first().and_then(value_type)),
                    _ => Observed::Other,
                },
                _ => Observed::Other,
            },
            Query::Callable { slot, name } => match self.globals.get(usize::from(slot)) {
                Some(Value::DefFunction(function)) => Observed::Function(*function),
                Some(Value::Undefined) => match self.builtin_for_name(name) {
                    Some(Value::Builtin(Builtins::Type(Type::Range))) => Observed::BuiltinRange,
                    Some(Value::Builtin(Builtins::Function(BuiltinsFunctions::Len))) => Observed::BuiltinLen,
                    Some(Value::Builtin(Builtins::Function(BuiltinsFunctions::Ord))) => Observed::BuiltinOrd,
                    _ => Observed::Other,
                },
                _ => Observed::Other,
            },
        }
    }

    fn slot_value(&self, slot: SlotRef) -> Option<&Value> {
        match slot {
            SlotRef::Local(slot) => self.stack.get(self.current_frame.stack_base() + usize::from(slot)),
            SlotRef::Global(slot) => self.globals.get(usize::from(slot)),
            SlotRef::Const(function, index) => {
                let code = function.map_or(self.current_frame.code, |id| &self.interns.get_function(id).code);
                code.constants().get(usize::from(index))
            }
        }
    }

    /// The contents of an ASCII string value; each representation caches whether it is ASCII.
    fn ascii_str<'a>(&'a self, value: &'a Value) -> Option<&'a str> {
        let ascii = match value {
            Value::InternString(id) => self.interns.str_is_ascii(*id),
            Value::InlineString(text) => text.is_ascii(),
            Value::Ref(_) => value.get_as::<HeapStr>(self.heap).is_some_and(HeapStr::is_ascii),
            _ => false,
        };
        if ascii { value.as_str(self) } else { None }
    }

    /// Returns what the iterator on top of the operand stack iterates, with the three
    /// `ITER_*` words native code needs to advance it.
    fn iterator_state(&self) -> (Iterating, [i64; 3]) {
        let other = (Iterating::Other, [0; 3]);
        let Some(Value::Ref(id)) = self.stack.last() else {
            return other;
        };
        let (sequence, index) = match self.heap.read(*id) {
            HeapReadOutput::RangeIterator(iter) => {
                let (next, step, remaining) = iter.get(self.heap).native_state();
                return match i64::try_from(remaining) {
                    Ok(remaining) => (Iterating::Range, [next, remaining, step]),
                    Err(_) => other,
                };
            }
            HeapReadOutput::ListIterator(iter) => {
                let iter = iter.get(self.heap);
                (iter.list_id(), iter.native_index())
            }
            HeapReadOutput::TupleIterator(iter) => iter.get(self.heap).native_state(),
            HeapReadOutput::StringIterator(iter) => {
                return match iter.get(self.heap).native_suffix(self) {
                    Some(text) => {
                        let (address, len) = slice_words(text.as_bytes());
                        (Iterating::Str, [0, len, address])
                    }
                    None => other,
                };
            }
            _ => return other,
        };
        match (self.sequence_items(sequence), i64::try_from(index)) {
            (Some(items), Ok(next)) => {
                let (address, len) = slice_words(items);
                (
                    Iterating::Sequence(items.get(index).and_then(value_type)),
                    [next, len, address],
                )
            }
            _ => other,
        }
    }

    /// The items of a list, tuple or named tuple.
    fn sequence_items(&self, id: HeapId) -> Option<&[Value]> {
        let items = match self.heap.get(id) {
            HeapData::List(list) => Some(list.items()),
            data => SequenceItems::from_tuple(data),
        };
        items.map(SequenceItems::as_slice)
    }

    /// Copies the native code's inputs into `scratch`; `false` when a slot fails its guard.
    fn fill_scratch(&self, compiled: &Compiled, scratch: &mut [i64]) -> bool {
        scratch[Compiled::FUEL] = FUEL;
        scratch[Compiled::POLL_FUEL] = POLL_INTERVAL;
        let tracker: &ResourceTracker = self.heap.tracker();
        // Native code only hands this address back to `jit::translate::poll` during the call.
        scratch[Compiled::TRACKER] = ptr::from_ref(tracker).addr().cast_signed() as i64;
        // Frames the recursion limit still allows, found by asking about an impossible depth.
        let limit = match tracker.check_recursion_depth(usize::MAX - 1) {
            Err(ResourceError::Recursion { limit, .. }) => limit,
            _ => usize::MAX,
        };
        let room = limit.saturating_sub(self.recursion_depth).min(MAX_NATIVE_DEPTH);
        scratch[Compiled::DEPTH_LIMIT] = i64::try_from(room).unwrap_or(0);
        for (index, info) in compiled.slots.iter().enumerate() {
            let word = Compiled::slot_word(index);
            if let (SlotKind::Sequence, Some(Value::Ref(id))) = (info.kind, self.slot_value(info.slot)) {
                let Some(items) = self.sequence_items(*id) else {
                    return false;
                };
                (scratch[word], scratch[word + 1]) = slice_words(items);
            } else if info.kind == SlotKind::Dict {
                let Some(Value::Ref(id)) = self.slot_value(info.slot) else {
                    return false;
                };
                let HeapData::Dict(dict) = self.heap.get(*id) else {
                    return false;
                };
                // Native code only hands this address back to `dict_item` and `dict_contains`.
                scratch[word] = ptr::from_ref(dict).expose_provenance().cast_signed() as i64;
                scratch[word + 1] = i64::try_from(dict.len()).unwrap_or(0);
            } else if let (SlotKind::Typed(Ty::Str), true) = (info.kind, info.live_in) {
                let Some(text) = self.slot_value(info.slot).and_then(|value| self.ascii_str(value)) else {
                    return false;
                };
                (scratch[word], scratch[word + 2]) = slice_words(text.as_bytes());
            } else if info.live_in {
                scratch[word] = match (self.slot_value(info.slot), info.kind) {
                    (Some(Value::Int(value)), SlotKind::Typed(Ty::Int)) => *value,
                    (Some(Value::Float(value)), SlotKind::Typed(Ty::Float)) => value.to_bits().cast_signed(),
                    (Some(Value::Bool(value)), SlotKind::Typed(Ty::Bool)) => i64::from(*value),
                    (Some(Value::None), SlotKind::Typed(Ty::None)) | (Some(Value::Undefined), SlotKind::Unbound) => 0,
                    (Some(Value::DefFunction(found)), SlotKind::Function(function, fingerprint))
                        if *found == function
                            && self.interns.get_function(function).jit_fingerprint() == fingerprint =>
                    {
                        0
                    }
                    _ => return false,
                };
            }
        }
        if compiled.iterator != Iterating::Other {
            let (iterating, [next, remaining, step]) = self.iterator_state();
            // Any range suits code compiled for a range; a sequence must yield the same type next.
            if iterating != compiled.iterator {
                return false;
            }
            scratch[Compiled::ITER_NEXT] = next;
            scratch[Compiled::ITER_REMAINING] = remaining;
            scratch[Compiled::ITER_STEP] = step;
        }
        true
    }

    /// Copies what native code changed back into the frame, the globals and the iterator, then
    /// pushes the operand-stack values of the exit taken.
    ///
    /// Every new value is built before any slot is replaced: a string native code holds may
    /// borrow from the old value of a slot this writes.
    fn apply_scratch(&mut self, compiled: &Compiled, exit: usize, scratch: &[i64]) {
        let mut stored: SmallVec<[(SlotRef, Value); 8]> = SmallVec::new();
        for (index, info) in compiled.slots.iter().enumerate() {
            let word = Compiled::slot_word(index);
            if let (true, SlotKind::Typed(ty)) = (info.stored, info.kind)
                && (info.live_in || scratch[word + 1] != 0)
            {
                let value = if ty == Ty::Str {
                    self.str_value(compiled, scratch[word], scratch[word + 2])
                } else {
                    scratch_value(ty, scratch[word])
                };
                stored.push((info.slot, value));
            }
        }
        let mut words = scratch[Compiled::EXIT_STACK..].iter().copied();
        let pushed: SmallVec<[Value; 8]> = compiled.exits[exit]
            .stack
            .iter()
            .map(|shape| self.materialize(compiled, shape, &mut words))
            .collect();

        for (slot, value) in stored {
            let target = match slot {
                SlotRef::Local(slot) => {
                    let index = self.current_frame.stack_base() + usize::from(slot);
                    &mut self.stack[index]
                }
                SlotRef::Global(slot) => &mut self.globals[usize::from(slot)],
                SlotRef::Const(..) => unreachable!("native code never stores to a constant"),
            };
            let old = mem::replace(target, value);
            old.drop_with(self);
        }
        if compiled.iterator != Iterating::Other
            && let Some(Value::Ref(id)) = self.stack.last()
        {
            let next = scratch[Compiled::ITER_NEXT];
            let index = usize::try_from(next).unwrap_or(0);
            match self.heap.read(*id) {
                HeapReadOutput::RangeIterator(iter) => {
                    let remaining = usize::try_from(scratch[Compiled::ITER_REMAINING]).unwrap_or(0);
                    iter.get_mut(self.heap).set_native_state(next, remaining);
                }
                HeapReadOutput::ListIterator(iter) => iter.get_mut(self.heap).set_native_index(index),
                HeapReadOutput::TupleIterator(iter) => iter.get_mut(self.heap).set_native_index(index),
                HeapReadOutput::StringIterator(iter) => iter.get_mut(self.heap).native_advance(index),
                _ => {}
            }
        }
        for value in pushed {
            self.push(value);
        }
    }

    /// The string native code holds as `address` and `len`: the value it was read from if it
    /// is a whole string in one of the unit's slots, which keeps its identity, else a copy.
    fn str_value(&self, compiled: &Compiled, address: i64, len: i64) -> Value {
        compiled
            .slots
            .iter()
            .filter(|info| info.live_in && info.kind == SlotKind::Typed(Ty::Str))
            .filter_map(|info| self.slot_value(info.slot))
            .find(|value| {
                value
                    .as_str(self)
                    .is_some_and(|text| slice_words(text.as_bytes()) == (address, len))
            })
            .map_or_else(|| self.copy_str(address, len), |value| value.clone_with_heap(self.heap))
    }

    /// Copies ASCII bytes native code borrowed into a new string.
    fn copy_str(&self, address: i64, len: i64) -> Value {
        // SAFETY: native code only produces sub-ranges of strings this VM lent it for the call
        // that has just returned, and nothing has touched the heap or the frame since.
        let bytes = unsafe {
            jit::borrowed_bytes(
                ptr::with_exposed_provenance(usize::try_from(address.cast_unsigned()).unwrap_or_default()),
                len,
            )
        };
        Value::from_str(str::from_utf8(bytes).unwrap_or_default(), self.heap)
    }

    /// Builds one value from its description, taking its words from `words`.
    fn materialize(&self, compiled: &Compiled, shape: &Materialize, words: &mut impl Iterator<Item = i64>) -> Value {
        let mut word = || words.next().unwrap_or(0);
        match shape {
            Materialize::Value(Ty::None) => Value::None,
            Materialize::Value(ty) => scratch_value(*ty, word()),
            Materialize::RangeIter => {
                let (next, step, remaining) = (word(), word(), word());
                RangeIterator::allocate_native(next, step, usize::try_from(remaining).unwrap_or(0), self.heap)
            }
            Materialize::Range => {
                let (start, stop, step) = (word(), word(), word());
                Value::allocate(Range::new(start, stop, step), self.heap)
            }
            Materialize::Tuple(items) => {
                let items: TupleVec = items
                    .iter()
                    .map(|item| self.materialize(compiled, item, words))
                    .collect();
                Tuple::allocate(items, self.heap)
            }
            Materialize::Global(slot) => self.globals[usize::from(*slot)].clone_with_heap(self),
            Materialize::BuiltinRange => Value::Builtin(Builtins::Type(Type::Range)),
            Materialize::BuiltinLen => Value::Builtin(Builtins::Function(BuiltinsFunctions::Len)),
            Materialize::BuiltinOrd => Value::Builtin(Builtins::Function(BuiltinsFunctions::Ord)),
            Materialize::Str => {
                let (address, len) = (word(), word());
                self.str_value(compiled, address, len)
            }
            Materialize::Dynamic => {
                let (tag, bits) = (word(), word());
                let ty = [Ty::Int, Ty::Float, Ty::Bool, Ty::None]
                    .into_iter()
                    .find(|ty| type_tag(*ty) == tag)
                    .unwrap_or(Ty::None);
                scratch_value(ty, bits)
            }
            Materialize::Slot(slot) => match self.slot_value(*slot) {
                Some(value) => value.clone_with_heap(self),
                None => Value::Undefined,
            },
        }
    }
}

/// The address and length of a slice as the scratch words native code holds for it.
fn slice_words<T>(items: &[T]) -> (i64, i64) {
    let address = items.as_ptr().expose_provenance().cast_signed() as i64;
    (address, i64::try_from(items.len()).unwrap_or(0))
}

/// The unboxed type of a value, if native code has one for it.
fn value_type(value: &Value) -> Option<Ty> {
    match value {
        Value::Int(_) => Some(Ty::Int),
        Value::Float(_) => Some(Ty::Float),
        Value::Bool(_) => Some(Ty::Bool),
        Value::None => Some(Ty::None),
        _ => None,
    }
}

/// Boxes a scratch word native code wrote for a value of type `ty`.
fn scratch_value(ty: Ty, word: i64) -> Value {
    match ty {
        Ty::Int => Value::Int(word),
        Ty::Float => Value::Float(f64::from_bits(word.cast_unsigned())),
        Ty::Bool => Value::Bool(word != 0),
        // Strings take two words and are copied by `VM::copy_str`.
        Ty::None | Ty::Str => Value::None,
    }
}
