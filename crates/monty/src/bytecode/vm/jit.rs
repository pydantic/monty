//! VM side of the experimental native compiler: entering and leaving native code.
//!
//! See [`crate::jit`] for the design. This is the only code that moves values between the
//! interpreter's boxed [`Value`]s and the scratch array native code works on.

#![expect(unsafe_code)]

use std::{mem, ptr, slice};

use monty_types::{BuiltinsFunctions, ResourceError, ResourceTracker};
use smallvec::{SmallVec, smallvec};

use super::{VM, call::CallResult};
use crate::{
    builtins::Builtins,
    heap::{HeapData, HeapId, HeapReadOutput},
    intern::FunctionId,
    jit::{
        self, Arena, Compiled, FUEL, Helpers, Iterating, Kind, Lent, MAX_NATIVE_DEPTH, Materialize, Observed,
        POLL_INTERVAL, Query, Region, Request, SlotInfo, SlotKind, SlotRef, Ty, type_tag,
    },
    types::{Dict, HeapStr, List, Range, RangeIterator, Tuple, Type, sequence::SequenceItems, tuple::TupleVec},
    value::Value,
};

/// The helpers native code calls to change the heap.
static HELPERS: Helpers = Helpers {
    list_append,
    seq_str_item,
    dict_lookup,
    dict_store,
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
            if !jit::worth_compiling(code, self.interns, header, kind) {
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
                helpers: &HELPERS,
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
        // Strings native code builds; dropped once `apply_scratch` has copied what the exit kept.
        let mut arena = Arena::default();
        scratch[Compiled::ARENA] = ptr::from_mut(&mut arena).expose_provenance().cast_signed() as i64;
        scratch[Compiled::UNIT] = ptr::from_ref::<Compiled>(&compiled).expose_provenance().cast_signed() as i64;
        // Taken last: the helpers use this pointer while `self` is otherwise unused, until `run` returns.
        scratch[Compiled::VM] = ptr::from_mut(self).expose_provenance().cast_signed() as i64;
        let exit = compiled.run(&mut scratch);
        self.apply_scratch(&compiled, exit, &scratch);
        for value in arena.take_replaced() {
            value.drop_with(self);
        }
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
                    (HeapData::Dict(dict), _) => Observed::Dict(dict.first_value().and_then(|v| self.native_type(v))),
                    (HeapData::List(_), Some(items)) => Observed::List(items.first().and_then(|v| self.native_type(v))),
                    (_, Some(items)) => Observed::Sequence(items.first().and_then(|v| self.native_type(v))),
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
                    Iterating::Sequence(items.get(index).and_then(|item| self.native_type(item))),
                    [next, len, address],
                )
            }
            _ => other,
        }
    }

    /// The type native code holds a value as, if it has one: unboxed, or an ASCII string.
    fn native_type(&self, value: &Value) -> Option<Ty> {
        match value {
            Value::Int(_) => Some(Ty::Int),
            Value::Float(_) => Some(Ty::Float),
            Value::Bool(_) => Some(Ty::Bool),
            Value::None => Some(Ty::None),
            other => self.ascii_str(other).map(|_| Ty::Str),
        }
    }

    /// Writes a value native code can hold to `TEMP`, and a string's length to `TEMP_LEN`, and
    /// returns its [`type_tag`]; -3 for any other value and -1 when the arena is full.
    ///
    /// A string is borrowed where it is, and a heap string recorded as lent, unless its bytes
    /// are inside the `Value`, which moves when its container grows: those are copied.
    fn write_native(&self, value: &Value, scratch: &mut [i64]) -> i64 {
        let (ty, word) = match value {
            Value::Int(value) => (Ty::Int, *value),
            Value::Float(value) => (Ty::Float, value.to_bits().cast_signed()),
            Value::Bool(value) => (Ty::Bool, i64::from(*value)),
            Value::None => (Ty::None, 0),
            other => {
                let Some(text) = self.ascii_str(other) else {
                    return -3;
                };
                // SAFETY: `scratch` belongs to the call in progress.
                let arena = unsafe { arena(scratch) };
                let origin = match other {
                    Value::InlineString(_) => {
                        let Some(block) = arena.alloc(text.len()) else {
                            return -1;
                        };
                        block.copy_from_slice(text.as_bytes());
                        (scratch[Compiled::TEMP], scratch[Compiled::TEMP_LEN]) = slice_words(block);
                        return type_tag(Ty::Str);
                    }
                    Value::Ref(id) => Lent::Heap(*id),
                    Value::InternString(id) => Lent::Intern(*id),
                    _ => return -3,
                };
                let (address, len) = slice_words(text.as_bytes());
                // Empty strings may share an address, so they are not told apart.
                if len > 0 && !arena.lend(address, len, origin) {
                    return -1;
                }
                (scratch[Compiled::TEMP], scratch[Compiled::TEMP_LEN]) = (address, len);
                return type_tag(Ty::Str);
            }
        };
        scratch[Compiled::TEMP] = word;
        type_tag(ty)
    }

    /// The dict in `slots[slot]` of the running unit.
    fn slot_dict(&self, compiled: &Compiled, slot: i64) -> Option<&Dict> {
        let info = compiled.slots.get(usize::try_from(slot).ok()?)?;
        match self.slot_value(info.slot)? {
            Value::Ref(id) => match self.heap.get(*id) {
                HeapData::Dict(dict) => Some(dict),
                _ => None,
            },
            _ => None,
        }
    }

    /// A new list of the `count` strings whose `(address, length)` pairs start at `address`.
    fn strs_value(&self, compiled: &Compiled, scratch: &[i64], address: i64, count: i64) -> Value {
        let count = usize::try_from(count).unwrap_or(0);
        // SAFETY: native code only produces such pairs through `str_split`, which wrote `count`
        // of them to an arena that lives until `run_native` has applied the exit.
        let pairs =
            unsafe { slice::from_raw_parts(ptr::with_exposed_provenance::<[i64; 2]>(self::address(address)), count) };
        let items = pairs
            .iter()
            .map(|[address, len]| self.str_value(compiled, scratch, *address, *len))
            .collect();
        List::allocate(items, self.heap)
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
            if matches!(info.kind, SlotKind::Sequence | SlotKind::Dict) {
                let Some(words) = self.container_words(info) else {
                    return false;
                };
                (scratch[word], scratch[word + 1]) = words;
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

    /// The two scratch words of a slot that must hold a list, tuple or dict: where its items
    /// or the `Dict` are and how many there are. `None` when it holds something else.
    fn container_words(&self, info: &SlotInfo) -> Option<(i64, i64)> {
        let Some(Value::Ref(id)) = self.slot_value(info.slot) else {
            return None;
        };
        match (info.kind, self.heap.get(*id)) {
            (SlotKind::Dict, HeapData::Dict(dict)) => {
                // Native code only hands this address back to the dict helpers.
                let address = ptr::from_ref(dict).expose_provenance().cast_signed() as i64;
                Some((address, i64::try_from(dict.len()).unwrap_or(0)))
            }
            (SlotKind::Sequence, data) if !info.list || matches!(data, HeapData::List(_)) => {
                self.sequence_items(*id).map(slice_words)
            }
            _ => None,
        }
    }

    /// Writes the words of every container again, after a helper changed one of them: a list
    /// that grew has moved, and another slot or the loop's iterator may hold the same list.
    fn refresh_scratch(&self, compiled: &Compiled, scratch: &mut [i64]) {
        for (index, info) in compiled.slots.iter().enumerate() {
            if let Some(words) = self.container_words(info) {
                let word = Compiled::slot_word(index);
                (scratch[word], scratch[word + 1]) = words;
            }
        }
        if let Iterating::Sequence(_) = compiled.iterator {
            let (_, [_, remaining, step]) = self.iterator_state();
            scratch[Compiled::ITER_REMAINING] = remaining;
            scratch[Compiled::ITER_STEP] = step;
        }
    }

    /// Boxes a value native code holds as a [`type_tag`], its bits and a string's length.
    fn native_value(&self, compiled: &Compiled, scratch: &[i64], tag: i64, bits: i64, len: i64) -> Value {
        if tag == type_tag(Ty::Str) {
            self.str_value(compiled, scratch, bits, len)
        } else {
            let ty = [Ty::Int, Ty::Float, Ty::Bool]
                .into_iter()
                .find(|ty| type_tag(*ty) == tag)
                .unwrap_or(Ty::None);
            scratch_value(ty, bits)
        }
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
                let value = match ty {
                    Ty::Str => self.str_value(compiled, scratch, scratch[word], scratch[word + 2]),
                    Ty::Strs => self.strs_value(compiled, scratch, scratch[word], scratch[word + 2]),
                    _ => scratch_value(ty, scratch[word]),
                };
                stored.push((info.slot, value));
            }
        }
        let mut words = scratch[Compiled::EXIT_STACK..].iter().copied();
        let pushed: SmallVec<[Value; 8]> = compiled.exits[exit]
            .stack
            .iter()
            .map(|shape| self.materialize(compiled, scratch, shape, &mut words))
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
        for (value, shape) in pushed.into_iter().zip(&compiled.exits[exit].stack) {
            match shape {
                // The receiver is the value just pushed, as `PrepareCallAttr` left it.
                Materialize::Method(name) if self.try_prepare_call_attr(*name) => {}
                // `value` is a new list that nothing else refers to.
                Materialize::StrsIter => match value.into_py_iter(self) {
                    Ok(CallResult::Value(iterator)) => self.push(iterator),
                    _ => unreachable!("a list's iterator is created without running code"),
                },
                _ => self.push(value),
            }
        }
    }

    /// The string native code holds as `address` and `len`: the value it was read from if it
    /// is a whole string, in one of the unit's slots or lent from a container, which keeps
    /// its identity, else a copy.
    fn str_value(&self, compiled: &Compiled, scratch: &[i64], address: i64, len: i64) -> Value {
        let original = compiled
            .slots
            .iter()
            .filter(|info| info.live_in && info.kind == SlotKind::Typed(Ty::Str))
            .filter_map(|info| self.slot_value(info.slot))
            .find(|value| {
                value
                    .as_str(self)
                    .is_some_and(|text| slice_words(text.as_bytes()) == (address, len))
            });
        // SAFETY: `scratch` belongs to a call in progress or one `run_native` is applying.
        match (original, unsafe { arena(scratch) }.lent(address, len)) {
            (Some(value), _) => value.clone_with_heap(self.heap),
            (None, Some(Lent::Heap(id))) => {
                self.heap.inc_ref(id);
                Value::Ref(id)
            }
            (None, Some(Lent::Intern(id))) => Value::InternString(id),
            (None, None) => self.copy_str(address, len),
        }
    }

    /// Copies ASCII bytes native code borrowed into a new string.
    fn copy_str(&self, address: i64, len: i64) -> Value {
        // SAFETY: native code only produces sub-ranges of strings this VM lent it for the call
        // that has just returned, and nothing has touched the heap or the frame since.
        let bytes = unsafe { jit::borrowed_bytes(ptr::with_exposed_provenance(self::address(address)), len) };
        Value::from_str(str::from_utf8(bytes).unwrap_or_default(), self.heap)
    }

    /// Builds one value from its description, taking its words from `words`.
    fn materialize(
        &self,
        compiled: &Compiled,
        scratch: &[i64],
        shape: &Materialize,
        words: &mut impl Iterator<Item = i64>,
    ) -> Value {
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
                    .map(|item| self.materialize(compiled, scratch, item, words))
                    .collect();
                Tuple::allocate(items, self.heap)
            }
            Materialize::Global(slot) => self.globals[usize::from(*slot)].clone_with_heap(self),
            Materialize::BuiltinRange => Value::Builtin(Builtins::Type(Type::Range)),
            Materialize::BuiltinLen => Value::Builtin(Builtins::Function(BuiltinsFunctions::Len)),
            Materialize::BuiltinOrd => Value::Builtin(Builtins::Function(BuiltinsFunctions::Ord)),
            Materialize::Str => {
                let (address, len) = (word(), word());
                self.str_value(compiled, scratch, address, len)
            }
            Materialize::Strs | Materialize::StrsIter => {
                let (address, count) = (word(), word());
                self.strs_value(compiled, scratch, address, count)
            }
            Materialize::Dynamic => {
                let (tag, bits) = (word(), word());
                let ty = [Ty::Int, Ty::Float, Ty::Bool, Ty::None]
                    .into_iter()
                    .find(|ty| type_tag(*ty) == tag)
                    .unwrap_or(Ty::None);
                scratch_value(ty, bits)
            }
            // Pushed by `apply_scratch`, which needs the receiver on the stack first.
            Materialize::Method(_) => Value::Undefined,
            Materialize::Slot(slot) => match self.slot_value(*slot) {
                Some(value) => value.clone_with_heap(self),
                None => Value::Undefined,
            },
        }
    }
}

/// The VM, the running unit and its scratch words, for a helper native code called.
///
/// # Safety
/// `scratch` must be the pointer `Compiled::run` passed to native code, during that call.
unsafe fn context<'a, 'h>(scratch: *mut i64) -> (&'a mut VM<'h>, &'a Compiled, &'a mut [i64]) {
    // SAFETY: `run_native` stored both addresses before `run` and uses neither the VM nor the
    // scratch array until it returns; native code holds no reference into either across a call.
    unsafe {
        let compiled = &*ptr::with_exposed_provenance::<Compiled>(address(*scratch.add(Compiled::UNIT)));
        let vm = &mut *ptr::with_exposed_provenance_mut::<VM<'h>>(address(*scratch.add(Compiled::VM)));
        (vm, compiled, slice::from_raw_parts_mut(scratch, compiled.scratch_len()))
    }
}

/// The arena of the native call `scratch` belongs to.
///
/// # Safety
/// `scratch` must be the scratch array of a call `run_native` has started and not yet finished
/// applying, and no other reference to its arena may be live.
unsafe fn arena<'a>(scratch: &[i64]) -> &'a mut Arena {
    // SAFETY: `run_native` stored the address of an arena that outlives the call and its
    // `apply_scratch`, and touches it only after those.
    unsafe { &mut *ptr::with_exposed_provenance_mut::<Arena>(address(scratch[Compiled::ARENA])) }
}

/// The address native code holds as a scratch word.
fn address(word: i64) -> usize {
    usize::try_from(word.cast_unsigned()).unwrap_or_default()
}

/// Reads item `index` of a list or tuple of strings for native code, like `seq_item`: the
/// address and length of an ASCII string go to `TEMP` and `TEMP_LEN`.
extern "C" fn seq_str_item(scratch: *mut i64, items: *const Value, len: i64, index: i64) -> i64 {
    // SAFETY: native code passes the scratch pointer it was called with.
    let (vm, _, scratch) = unsafe { context(scratch) };
    let index = if index < 0 { index + len } else { index };
    match usize::try_from(index) {
        Ok(offset) if index < len => {
            // SAFETY: `items` and `len` are the slice of a live list or tuple from `scratch`,
            // which `refresh_scratch` rewrites whenever a helper changes a list.
            let item = unsafe { &*items.add(offset) };
            vm.write_native(item, scratch)
        }
        _ => -1,
    }
}

/// Looks an int or string key up in the dict in `slots[slot]`: the value goes to `TEMP` and
/// its [`type_tag`] is returned.
///
/// Returns -1 when only the interpreter can decide, -2 for a missing key and -3 for a value
/// native code cannot hold.
extern "C" fn dict_lookup(scratch: *mut i64, slot: i64, tag: i64, bits: i64, len: i64) -> i64 {
    // SAFETY: native code passes the scratch pointer it was called with.
    let (vm, compiled, scratch) = unsafe { context(scratch) };
    let Some(dict) = vm.slot_dict(compiled, slot) else {
        return -1;
    };
    let found = if tag == type_tag(Ty::Int) {
        dict.get_int_native(bits)
    } else if tag == type_tag(Ty::Str) {
        // SAFETY: native code holds ASCII strings that stay valid for the call.
        let key = unsafe { jit::borrowed_bytes(ptr::with_exposed_provenance(address(bits)), len) };
        Ok(dict.get_by_str(str::from_utf8(key).unwrap_or_default(), vm.heap, vm.interns))
    } else {
        Err(())
    };
    match found {
        Ok(Some(value)) => vm.write_native(value, scratch),
        Ok(None) => -2,
        Err(()) => -1,
    }
}

/// `dict[key] = value` for the dict in `slots[slot]`, with both given as native code holds them.
///
/// Returns 0, or -1 when the interpreter must do the store.
extern "C" fn dict_store(
    scratch: *mut i64,
    slot: i64,
    key_tag: i64,
    key_bits: i64,
    key_len: i64,
    tag: i64,
    bits: i64,
    len: i64,
) -> i64 {
    // SAFETY: native code passes the scratch pointer it was called with.
    let (vm, compiled, scratch) = unsafe { context(scratch) };
    let info = usize::try_from(slot).ok().and_then(|slot| compiled.slots.get(slot));
    let Some(Value::Ref(id)) = info.and_then(|info| vm.slot_value(info.slot)) else {
        return -1;
    };
    let HeapReadOutput::Dict(dict) = vm.heap.read(*id) else {
        return -1;
    };
    let key = vm.native_value(compiled, scratch, key_tag, key_bits, key_len);
    let value = vm.native_value(compiled, scratch, tag, bits, len);
    match dict.set(key, value, vm) {
        Ok(old) => {
            if let Some(old) = old {
                // Native code may hold the bytes of a string it read from this entry.
                // SAFETY: `scratch` belongs to the call in progress.
                unsafe { arena(scratch) }.keep(old);
            }
            vm.refresh_scratch(compiled, scratch);
            0
        }
        Err(_) => -1,
    }
}

/// Appends a value native code holds to the list in `slots[slot]`, for `list.append`.
///
/// Returns 0, or -1 having changed nothing when the interpreter must make the call.
extern "C" fn list_append(scratch: *mut i64, slot: i64, tag: i64, bits: i64, len: i64) -> i64 {
    // SAFETY: native code passes the scratch pointer it was called with.
    let (vm, compiled, scratch) = unsafe { context(scratch) };
    let info = usize::try_from(slot).ok().and_then(|slot| compiled.slots.get(slot));
    let Some(Value::Ref(id)) = info.and_then(|info| vm.slot_value(info.slot)) else {
        return -1;
    };
    let HeapReadOutput::List(list) = vm.heap.read(*id) else {
        return -1;
    };
    let item = vm.native_value(compiled, scratch, tag, bits, len);
    match list.append(vm, item) {
        Ok(()) => {
            vm.refresh_scratch(compiled, scratch);
            0
        }
        Err(_) => -1,
    }
}

/// The address and length of a slice as the scratch words native code holds for it.
fn slice_words<T>(items: &[T]) -> (i64, i64) {
    let address = items.as_ptr().expose_provenance().cast_signed() as i64;
    (address, i64::try_from(items.len()).unwrap_or(0))
}

/// Boxes a scratch word native code wrote for a value of type `ty`.
fn scratch_value(ty: Ty, word: i64) -> Value {
    match ty {
        Ty::Int => Value::Int(word),
        Ty::Float => Value::Float(f64::from_bits(word.cast_unsigned())),
        Ty::Bool => Value::Bool(word != 0),
        // Strings and string lists take two words and are copied by the VM.
        Ty::None | Ty::Str | Ty::Strs => Value::None,
    }
}
