//! VM side of the experimental native compiler: entering and leaving native code.
//!
//! See [`crate::jit`] for the design. This is the only code that moves values between the
//! interpreter's boxed [`Value`]s and the scratch array native code works on.

#![expect(unsafe_code)]

use std::{mem, ptr, slice};

use monty_types::{BuiltinsFunctions, ResourceError, ResourceTracker};
use smallvec::{SmallVec, smallvec};

use super::{FrameExit, FrameResult, VM, call::CallResult};
use crate::{
    args::ArgValues,
    builtins::Builtins,
    bytecode::{Code, Opcode},
    defer_drop,
    exception_private::{RunError, RunResult},
    heap::{HeapData, HeapId, HeapReadOutput},
    heap_traits::DropWithContext,
    intern::{FunctionId, StringId},
    jit::{
        self, Action, Arena, Builtin, Compiled, FUEL, Helpers, Intrinsic, Iterating, Kind, Lent, MAX_NATIVE_DEPTH,
        Materialize, Observed, POLL_INTERVAL, Query, Region, Request, SITE_DONE, SITE_EXHAUSTED, SITE_LEFT,
        SITE_REFUSED, Site, SlotInfo, SlotKind, SlotRef, Ty, type_tag,
    },
    modules::{ModuleFunctions, math::MathFunctions, random::RandomFunctions},
    py_value::PyValue,
    types::{
        Dict, HeapStr, List, PyTrait, Range, RangeIterator, Tuple, Type, itertools::ItertoolsIter,
        random::RandomTarget, sequence::SequenceItems, tuple::TupleVec,
    },
    value::Value,
};

/// The helpers native code calls to change the heap.
static HELPERS: Helpers = Helpers {
    list_append,
    seq_str_item,
    dict_lookup,
    dict_store,
    site,
    pair_item,
    random_next,
    module_call,
    list_store,
    nested_item,
    nested_store,
};

/// The builtins native code has its own code for, with the value each name resolves to.
const BUILTINS: [(Builtin, Builtins); 5] = [
    (Builtin::Int, Builtins::Type(Type::Int)),
    (Builtin::Float, Builtins::Type(Type::Float)),
    (Builtin::Abs, Builtins::Function(BuiltinsFunctions::Abs)),
    (Builtin::Min, Builtins::Function(BuiltinsFunctions::Min)),
    (Builtin::Max, Builtins::Function(BuiltinsFunctions::Max)),
];

/// How the interpreter continues after a site that native code could not carry on from.
pub(super) enum Outcome {
    /// The site raised: the dispatch loop routes the error through the frames. Boxed, like
    /// `Suspend`, so that the common outcomes of a site are small to pass around.
    Raise(Box<RunError>),
    /// The frame resumes at this offset, not at the exit's.
    Resume(usize),
    /// A callee's frame is current, and returns to after the site's instruction.
    Transferred,
    /// The call must suspend for the host.
    Suspend(Box<CallResult>),
}

/// How one site ended inside the VM.
enum Stepped {
    Done,
    /// The truth an [`Action::Truth`] computed.
    Truth(bool),
    /// A `ForIter` popped its exhausted iterator; the offset is where its loop ends.
    Exhausted(usize),
    Left(Outcome),
}

/// The native call in progress, saved and restored around a nested one.
#[derive(Default)]
pub(super) struct JitState<'h> {
    /// Address of the scratch array while a site runs code that may push a frame, else 0.
    scratch: usize,
    /// Set once [`VM::jit_sync_globals`] has run for the site in progress.
    synced: bool,
    /// Where the native frame's locals start in the stack.
    base: usize,
    /// Stack length on entry: values a site left for native code are above it.
    bottom: usize,
    code: Option<&'h Code>,
    outcome: Option<Outcome>,
    /// How the last native call of this frame ended, for [`VM::native_left`].
    left: Option<Outcome>,
    /// The stack above `bottom` has one entry per value of the exit taken, see [`VM::expand`].
    expanded: bool,
}

impl VM<'_> {
    /// Runs the loop a backward jump has just returned to natively when it is hot and its live
    /// values pass the compiled code's guards, leaving the frame where native code left.
    ///
    /// Otherwise does nothing, and the interpreter carries on with the bytecode.
    ///
    /// Returns `true` when a site raised or began a call that suspends: the dispatch loop
    /// must then call [`Self::native_left`]. Kept to a flag so the loop's frame stays small.
    #[inline]
    pub(super) fn try_native(&mut self) -> bool {
        let header = self.current_frame.ip;
        if let Some(region) = self.current_frame.code.jit_loop(header)
            && region.is_hot()
        {
            self.enter_loop(region, header)
        } else {
            false
        }
    }

    /// Runs a hot loop natively and records how it ended. Out of line, so that the dispatch
    /// loop holds only the hotness test.
    #[inline(never)]
    fn enter_loop(&mut self, region: &Region, header: usize) -> bool {
        self.jit.left = self.run_native(region, header, Kind::Loop);
        matches!(self.jit.left, Some(Outcome::Raise(_) | Outcome::Suspend(_)))
    }

    /// Finishes what [`Self::try_native`] reported, as the dispatch loop would for the
    /// instruction the site ran: the error to route, or the exit of a call that suspends.
    #[cold]
    #[inline(never)]
    pub(super) fn native_left(&mut self) -> RunResult<Option<FrameExit>> {
        match self.jit.left.take() {
            Some(Outcome::Raise(error)) => Err(*error),
            Some(Outcome::Suspend(result)) => self.suspend_call_result(*result),
            _ => Ok(None),
        }
    }

    /// Runs the function whose frame was just pushed natively when it is hot and its arguments
    /// pass the guards, leaving the frame at a `ReturnValue` with the result on the stack.
    #[inline]
    pub(super) fn try_native_call(&mut self, function: FunctionId) {
        let region = self.current_frame.code.jit_entry();
        if region.is_hot() {
            // A direct function has no sites, so there is nothing to continue from.
            let _ = self.run_native(region, 0, Kind::Function(function));
        }
    }

    /// Compiles `region` if it has no native code yet, then runs it if its guards pass.
    ///
    /// Kept out of line: its scratch buffer would otherwise enlarge the dispatch loop's frame.
    #[inline(never)]
    fn run_native(&mut self, region: &Region, header: usize, kind: Kind) -> Option<Outcome> {
        let code = self.current_frame.code;
        if region.probing() {
            if !jit::worth_compiling(code, self.interns, header, kind) {
                region.disable();
            }
            return None;
        }
        let state = JitState {
            base: self.current_frame.stack_base(),
            bottom: self.stack.len(),
            code: Some(code),
            ..JitState::default()
        };
        // A site may run Python code that enters native code again.
        let saved = mem::replace(&mut *self.jit, state);
        let outcome = self.run_compiled(region, header, kind, code);
        *self.jit = saved;
        outcome
    }

    /// The body of [`Self::run_native`], with `self.jit` describing this frame.
    fn run_compiled(&mut self, region: &Region, header: usize, kind: Kind, code: &Code) -> Option<Outcome> {
        if kind == Kind::Loop && self.iterator_exhausted(code, header) {
            return None;
        }
        let compile = || {
            jit::compile(&Request {
                code,
                header,
                kind,
                interns: self.interns,
                iterator: self.iterator_state().0,
                stack_top: self.jit.bottom.saturating_sub(self.jit.base),
                observe: &|query| self.observe(query),
                helpers: &HELPERS,
            })
        };
        let compiled = region.compiled(compile)?;

        let mut scratch: SmallVec<[i64; 64]> = smallvec![0; compiled.scratch_len()];
        // Strings native code builds; dropped once `apply_scratch` has copied what the exit kept.
        // With sites, Python code can free or move what native code borrows, so it is pinned.
        let mut arena = Arena::new(!compiled.sites.is_empty());
        scratch[Compiled::ARENA] = ptr::from_mut(&mut arena).expose_provenance().cast_signed() as i64;
        if !self.fill_scratch(&compiled, &mut scratch) {
            for value in arena.take_replaced() {
                value.drop_with(self);
            }
            region.guard_failed();
            return None;
        }
        scratch[Compiled::UNIT] = ptr::from_ref::<Compiled>(&compiled).expose_provenance().cast_signed() as i64;
        // Taken last: the helpers use this pointer while `self` is otherwise unused, until `run` returns.
        scratch[Compiled::VM] = ptr::from_mut(self).expose_provenance().cast_signed() as i64;
        let exit = compiled.run(&mut scratch);
        jit::count_native_run();
        let outcome = self.jit.outcome.take();
        self.apply_scratch(&compiled, exit, &scratch);
        for value in arena.take_replaced() {
            value.drop_with(self);
        }
        match outcome {
            None => self.current_frame.ip = compiled.exits[exit].resume,
            Some(Outcome::Resume(ip)) => self.current_frame.ip = ip,
            // The site left the frames as the interpreter's own instruction would have.
            Some(Outcome::Raise(_) | Outcome::Transferred | Outcome::Suspend(_)) => {}
        }

        let back_edges = FUEL - scratch[Compiled::FUEL];
        compiled.count_run(exit, back_edges);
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
        outcome
    }

    /// Whether the loop at `header` is a `for` whose iterator has nothing left. The interpreter
    /// ends such a loop: it has no next item to compile for or to check a guard against.
    fn iterator_exhausted(&self, code: &Code, header: usize) -> bool {
        code.bytecode().get(header) == Some(&(Opcode::ForIter as u8))
            && match self.iterator_state() {
                (Iterating::Sequence(_), [next, len, _]) => next >= len,
                (Iterating::Range | Iterating::Str, [_, remaining, _]) => remaining == 0,
                _ => false,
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
                    _ => Observed::Object,
                },
                Some(Value::Undefined) | None => Observed::Other,
                Some(_) => Observed::Object,
            },
            Query::ModuleFn { slot, name, pure } => {
                let name = self.interns.get_str(name);
                match self.module_function(slot, name) {
                    Some((ty, effect_free)) if effect_free || !pure => {
                        let module = self.bundled_code(slot);
                        let intrinsic = self
                            .module_function_value(slot, name)
                            .and_then(intrinsic)
                            .filter(|_| module != 0);
                        Observed::ModuleFn(ty, intrinsic.map(|intrinsic| (intrinsic, module)))
                    }
                    _ => Observed::Other,
                }
            }
            Query::Nested(slot) => {
                let first = |value: &Value| match value {
                    Value::Ref(id) => self.sequence_items(*id).and_then(<[Value]>::first),
                    _ => None,
                };
                self.slot_value(slot)
                    .and_then(first)
                    .and_then(first)
                    .and_then(|item| self.native_type(item))
                    .map_or(Observed::Other, Observed::Typed)
            }
            Query::Callable { slot, name } => match self.globals.get(usize::from(slot)) {
                Some(Value::DefFunction(function)) => Observed::Function(*function),
                Some(Value::Undefined) => match self.builtin_for_name(name) {
                    Some(Value::Builtin(Builtins::Type(Type::Range))) => Observed::BuiltinRange,
                    Some(Value::Builtin(Builtins::Function(BuiltinsFunctions::Len))) => Observed::BuiltinLen,
                    Some(Value::Builtin(Builtins::Function(BuiltinsFunctions::Ord))) => Observed::BuiltinOrd,
                    Some(Value::Builtin(builtin)) => BUILTINS
                        .iter()
                        .find(|(_, value)| *value == builtin)
                        .map_or(Observed::Other, |(native, _)| Observed::Builtin(*native)),
                    _ => Observed::Other,
                },
                _ => Observed::Other,
            },
        }
    }

    fn slot_value(&self, slot: SlotRef) -> Option<&Value> {
        match slot {
            SlotRef::Local(slot) => self.stack.get(self.jit.base + usize::from(slot)),
            SlotRef::Global(slot) => self.globals.get(usize::from(slot)),
            SlotRef::Const(function, index) => {
                let code = match function {
                    Some(id) => &self.interns.get_function(id).code,
                    None => self.jit.code?,
                };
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
            HeapReadOutput::Itertools(_) => {
                return (self.lazy_iterating(*id), [0; 3]);
            }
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
                let iterating = match items.get(index) {
                    Some(item) => match (self.native_type(item), self.pair_types(item)) {
                        (None, Some((first, second))) => Iterating::Pairs(first, second),
                        (ty, _) => Iterating::Sequence(ty),
                    },
                    None => Iterating::Sequence(None),
                };
                (iterating, [next, len, address])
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
                    Value::Ref(id) => {
                        if arena.pins() {
                            if !arena.has_room() {
                                return -1;
                            }
                            self.heap.inc_ref(*id);
                            arena.keep(Value::Ref(*id));
                        }
                        Lent::Heap(*id)
                    }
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
            if !self.fill_slot(info, Compiled::slot_word(index), scratch, info.live_in) {
                return false;
            }
        }
        self.fill_room(compiled, scratch);
        if compiled.iterator != Iterating::Other {
            let (iterating, [next, remaining, step]) = self.iterator_state();
            // Any range suits code compiled for a range; a sequence must yield the same type next.
            if iterating != compiled.iterator {
                return false;
            }
            scratch[Compiled::ITER_NEXT] = next;
            scratch[Compiled::ITER_REMAINING] = remaining;
            scratch[Compiled::ITER_STEP] = step;
            self.load_lazy(compiled, scratch, true);
        }
        true
    }

    /// Writes the scratch words of one slot from the variable, which holds a value when
    /// `assigned`; `false` when it fails the slot's guard.
    fn fill_slot(&self, info: &SlotInfo, word: usize, scratch: &mut [i64], assigned: bool) -> bool {
        if matches!(info.kind, SlotKind::Sequence | SlotKind::Dict) {
            let Some(words) = self.container_words(info) else {
                return false;
            };
            (scratch[word], scratch[word + 1]) = words;
        } else if let (SlotKind::Typed(Ty::Str), true) = (info.kind, assigned) {
            let Some(value) = self.slot_value(info.slot) else {
                return false;
            };
            let Some(text) = self.ascii_str(value) else {
                return false;
            };
            let mut words = slice_words(text.as_bytes());
            // SAFETY: `scratch` belongs to the call in progress.
            let arena = unsafe { arena(scratch) };
            if arena.pins() {
                match value {
                    // Its bytes are in the frame, which moves when a site grows the stack.
                    Value::InlineString(_) => {
                        let Some(block) = arena.alloc(text.len()) else {
                            return false;
                        };
                        block.copy_from_slice(text.as_bytes());
                        words = slice_words(block);
                    }
                    // Code a site runs can rebind a global while native code holds its bytes.
                    Value::Ref(id) if matches!(info.slot, SlotRef::Global(_)) => {
                        self.heap.inc_ref(*id);
                        arena.keep(Value::Ref(*id));
                    }
                    _ => {}
                }
            }
            (scratch[word], scratch[word + 2]) = words;
        } else if assigned {
            scratch[word] = match (self.slot_value(info.slot), info.kind) {
                (Some(Value::Int(value)), SlotKind::Typed(Ty::Int)) => *value,
                (Some(Value::Float(value)), SlotKind::Typed(Ty::Float)) => value.to_bits().cast_signed(),
                (Some(Value::Bool(value)), SlotKind::Typed(Ty::Bool)) => i64::from(*value),
                (Some(Value::None), SlotKind::Typed(Ty::None)) | (Some(Value::Undefined), SlotKind::Unbound) => 0,
                (Some(Value::DefFunction(found)), SlotKind::Function(function, fingerprint))
                    if *found == function && self.interns.get_function(function).jit_fingerprint() == fingerprint =>
                {
                    0
                }
                (Some(value), SlotKind::Obj) if !matches!(value, Value::Undefined) => {
                    if info.bundled {
                        self.bundled_code(info.slot)
                    } else {
                        0
                    }
                }
                _ => return false,
            };
        }
        true
    }

    /// Whether a typed slot holds a value: it was live on entry or native code has stored it.
    fn slot_assigned(info: &SlotInfo, index: usize, scratch: &[i64]) -> bool {
        info.live_in || (info.stored && scratch[Compiled::slot_word(index) + 1] != 0)
    }

    /// Writes the module's globals with the typed values native code holds for them, before
    /// code a site called can read them. Called wherever a frame is pushed.
    pub(crate) fn jit_sync_globals(&mut self) {
        let address = mem::take(&mut self.jit.scratch);
        if address == 0 {
            return;
        }
        self.jit.synced = true;
        // SAFETY: a site stored the scratch address of the native call that called it. That
        // call is suspended in the site, which holds no reference to the words meanwhile.
        let (compiled, scratch) = unsafe { unit(ptr::with_exposed_provenance_mut(address)) };
        for (index, info) in compiled.slots.iter().enumerate() {
            if let (SlotRef::Global(slot), SlotKind::Typed(ty), true) = (info.slot, info.kind, info.stored)
                && Self::slot_assigned(info, index, scratch)
            {
                let value = self.typed_value(compiled, scratch, ty, Compiled::slot_word(index));
                let old = mem::replace(&mut self.globals[usize::from(slot)], value);
                // Native code may hold the bytes of the string this replaces.
                // SAFETY: `scratch` belongs to the call in progress.
                unsafe { arena(scratch) }.keep(old);
            }
        }
    }

    /// Reads every global slot again after code a site called may have changed the globals.
    /// `false` when one no longer passes its guard, so native code cannot carry on.
    fn refill_globals(&self, compiled: &Compiled, scratch: &mut [i64]) -> bool {
        compiled.slots.iter().enumerate().all(|(index, info)| {
            let assigned = match info.kind {
                SlotKind::Typed(_) => Self::slot_assigned(info, index, scratch),
                _ => info.live_in,
            };
            !matches!(info.slot, SlotRef::Global(_))
                || self.fill_slot(info, Compiled::slot_word(index), scratch, assigned)
        })
    }

    /// The value of a typed slot whose words start at `word`.
    fn typed_value(&self, compiled: &Compiled, scratch: &[i64], ty: Ty, word: usize) -> Value {
        match ty {
            Ty::Str => self.str_value(compiled, scratch, scratch[word], scratch[word + 2]),
            Ty::Strs => self.strs_value(compiled, scratch, scratch[word], scratch[word + 2]),
            _ => scratch_value(ty, scratch[word]),
        }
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
            (SlotKind::Sequence, data) if !info.list || matches!(data, HeapData::List(_)) => self.items_words(*id),
            _ => None,
        }
    }

    /// The list in a container slot native code may call list methods on.
    fn slot_list(&self, info: &SlotInfo) -> Option<HeapId> {
        match self.slot_value(info.slot) {
            Some(Value::Ref(id)) if info.list && matches!(self.heap.get(*id), HeapData::List(_)) => Some(*id),
            _ => None,
        }
    }

    /// Writes, for each list native code may append to, the item count its buffer has room
    /// for: native code appends numbers up to it without a call. A list two slots hold gets
    /// 0, since each slot has its own count.
    fn fill_room(&self, compiled: &Compiled, scratch: &mut [i64]) {
        let lists: SmallVec<[(usize, HeapId); 8]> = compiled
            .containers
            .iter()
            .filter_map(|index| Some((*index, self.slot_list(&compiled.slots[*index])?)))
            .collect();
        for (index, id) in &lists {
            let shared = lists.iter().filter(|(_, other)| other == id).count() > 1;
            let room = match self.heap.get(*id) {
                HeapData::List(list) if !shared => i64::try_from(list.native_buffer().2).unwrap_or(0),
                _ => 0,
            };
            scratch[Compiled::slot_word(*index) + 2] = room;
        }
    }

    /// Makes each list take in the items native code appended after its last one, which
    /// [`Compiled::PENDING`] reports: the slot's count word is then ahead of the list's length.
    fn sync_appends(&mut self, compiled: &Compiled, scratch: &[i64]) {
        for index in &compiled.containers {
            let word = Compiled::slot_word(*index);
            let (Some(id), Ok(count)) = (
                self.slot_list(&compiled.slots[*index]),
                usize::try_from(scratch[word + 1]),
            ) else {
                continue;
            };
            let HeapReadOutput::List(list) = self.heap.read(id) else {
                continue;
            };
            let (_, len, capacity) = list.get(self.heap).native_buffer();
            if len < count && count <= capacity && scratch[word + 2] != 0 {
                // SAFETY: native code appends only below the room the VM reported, which was
                // this list's capacity, and writes a number, bool or `None` for each item.
                unsafe { list.get_mut(self.heap).native_items_mut().set_len(count) };
            }
        }
    }

    /// A non-zero code for the bundled module in `slot`, whose attributes cannot be rebound;
    /// 0 for anything else.
    fn bundled_code(&self, slot: SlotRef) -> i64 {
        let Some(Value::Ref(id)) = self.slot_value(slot) else {
            return 0;
        };
        match self.heap.get(*id) {
            HeapData::Module(module) => module
                .bundled_name()
                .and_then(|name| i64::try_from(name.index()).ok())
                .map_or(0, |name| name + 1),
            _ => 0,
        }
    }

    /// Writes the module code of every slot native code checks before an intrinsic, after a
    /// site ran code that may have rebound one.
    fn refresh_modules(&self, compiled: &Compiled, scratch: &mut [i64]) {
        for (index, info) in compiled.slots.iter().enumerate() {
            if info.bundled {
                scratch[Compiled::slot_word(index)] = self.bundled_code(info.slot);
            }
        }
    }

    /// Writes the words of every container again, after a helper changed one of them: a list
    /// that grew has moved, and another slot or the loop's iterator may hold the same list.
    fn refresh_scratch(&self, compiled: &Compiled, scratch: &mut [i64]) {
        for index in &compiled.containers {
            if let Some(words) = self.container_words(&compiled.slots[*index]) {
                let word = Compiled::slot_word(*index);
                (scratch[word], scratch[word + 1]) = words;
            }
        }
        self.fill_room(compiled, scratch);
        // A source may be a list that grew; native code holds the indexes.
        self.load_lazy(compiled, scratch, false);
        if let Iterating::Sequence(_) | Iterating::Pairs(..) = compiled.iterator {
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
        if scratch[Compiled::PENDING] != 0 {
            self.sync_appends(compiled, scratch);
        }
        self.flush_lazy(compiled, scratch);
        // SAFETY: `scratch` belongs to the call `run_native` is applying.
        unsafe { arena(scratch) }.remember_copies();
        let mut stored: SmallVec<[(SlotRef, Value); 8]> = SmallVec::new();
        for (index, info) in compiled.slots.iter().enumerate() {
            // A set bit: the VM's value is newer than the one native code holds.
            let kept = index < 64 && scratch[Compiled::KEEP] & (1 << index) != 0;
            if let (true, SlotKind::Typed(ty), false) = (info.stored, info.kind, kept)
                && Self::slot_assigned(info, index, scratch)
            {
                stored.push((
                    info.slot,
                    self.typed_value(compiled, scratch, ty, Compiled::slot_word(index)),
                ));
            }
        }
        let mut words = scratch[Compiled::EXIT_STACK..].iter().copied();
        let pushed: SmallVec<[Value; 8]> = compiled.exits[exit]
            .stack
            .iter()
            .map(|shape| self.materialize(compiled, scratch, shape, &mut words))
            .collect();

        for (slot, value) in stored {
            self.store_slot(slot, value);
        }
        if compiled.iterator != Iterating::Other
            && let Some(Value::Ref(id)) = self.jit.bottom.checked_sub(1).and_then(|top| self.stack.get(top))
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
        // Values the sites left on the stack go between the ones the exit describes. A callee's
        // frame, if a site pushed one, is above them and goes back where it was.
        let start = self.jit.bottom.min(self.stack.len());
        let above: SmallVec<[Value; 8]> = self.stack.drain(start..).collect();
        let mut above = above.into_iter();
        let expanded = mem::take(&mut self.jit.expanded);
        for (value, shape) in pushed.into_iter().zip(&compiled.exits[exit].stack) {
            if matches!(shape, Materialize::OnStack) {
                if let Some(value) = above.next() {
                    self.push(value);
                }
            } else {
                if expanded {
                    // The `Undefined` standing in for this value.
                    above.next();
                }
                self.push_shape(value, shape);
            }
        }
        self.stack.extend(above);
    }

    /// Pushes a value [`Self::materialize`] built for `shape`.
    fn push_shape(&mut self, value: Value, shape: &Materialize) {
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

    /// Replaces the value of a local of the native frame or of a global.
    fn store_slot(&mut self, slot: SlotRef, value: Value) {
        let target = match slot {
            SlotRef::Local(slot) => {
                let index = self.jit.base + usize::from(slot);
                &mut self.stack[index]
            }
            SlotRef::Global(slot) => &mut self.globals[usize::from(slot)],
            SlotRef::Const(..) => unreachable!("native code never stores to a constant"),
        };
        let old = mem::replace(target, value);
        old.drop_with(self);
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
        let arena = unsafe { arena(scratch) };
        match (original, arena.lent(address, len)) {
            (Some(value), _) => value.clone_with_heap(self.heap),
            (None, Some(Lent::Heap(id))) => {
                self.heap.inc_ref(id);
                Value::Ref(id)
            }
            (None, Some(Lent::Intern(id))) => Value::InternString(id),
            (None, None) => {
                let value = self.copy_str(address, len);
                // Two variables that held one string native code built must share the copy.
                if let (true, Value::Ref(id)) = (arena.remembers() && len > 0, &value) {
                    arena.lend(address, len, Lent::Heap(*id));
                }
                value
            }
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
            Materialize::Builtin(native) => BUILTINS
                .iter()
                .find(|(candidate, _)| candidate == native)
                .map_or(Value::None, |(_, value)| Value::Builtin(*value)),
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
            // Pushed by `push_shape`, which needs the receiver on the stack first; a value on
            // the stack is already where it belongs.
            Materialize::Method(_) | Materialize::OnStack => Value::Undefined,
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
        let scratch = slice::from_raw_parts_mut(scratch, compiled.scratch_len());
        // Before the helper reads any list: native code may have appended to one.
        if scratch[Compiled::PENDING] != 0 {
            vm.sync_appends(compiled, scratch);
            scratch[Compiled::PENDING] = 0;
        }
        (vm, compiled, scratch)
    }
}

/// The running unit and its scratch words.
///
/// # Safety
/// As [`context`], or `scratch` must belong to a native call suspended in a site, with no
/// other reference to its words live.
unsafe fn unit<'a>(scratch: *mut i64) -> (&'a Compiled, &'a mut [i64]) {
    // SAFETY: `run_native` stored the unit's address and keeps the unit alive until `run`
    // returns; the caller vouches for the words.
    unsafe {
        let compiled = &*ptr::with_exposed_provenance::<Compiled>(address(*scratch.add(Compiled::UNIT)));
        (compiled, slice::from_raw_parts_mut(scratch, compiled.scratch_len()))
    }
}

/// Performs site `index` of the running unit for native code, see [`Site`].
extern "C" fn site(scratch: *mut i64, index: i64) -> i64 {
    // SAFETY: native code passes the scratch pointer it was called with.
    let (vm, compiled, words) = unsafe { context(scratch) };
    let index = usize::try_from(index).unwrap_or(usize::MAX);
    compiled.count_site(index);
    let Some(site) = compiled.sites.get(index) else {
        return SITE_REFUSED;
    };
    // Code the site runs sees the `zip` or `enumerate` where native code left it.
    vm.flush_lazy(compiled, words);
    let status = vm.site(scratch, compiled, site);
    // SAFETY: the site has returned, so nothing else refers to the scratch words.
    let (vm, compiled, words) = unsafe { context(scratch) };
    // Any site may have advanced that iterator or rebound a module: a store does the
    // latter, and so can code a step runs.
    vm.load_lazy(compiled, words, true);
    if status == SITE_DONE || status == SITE_EXHAUSTED {
        vm.refresh_modules(compiled, words);
    }
    status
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

/// Reads both items of the pair at `index` of a list or tuple for native code: the first goes
/// to `TEMP` and the second to `TEMP_LEN`.
///
/// Returns 16 times the first item's [`type_tag`] plus the second's, or -1 when the item is
/// not a pair of numbers, bools or `None`.
extern "C" fn pair_item(scratch: *mut i64, items: *const Value, len: i64, index: i64) -> i64 {
    // SAFETY: native code passes the scratch pointer it was called with.
    let (vm, _, scratch) = unsafe { context(scratch) };
    let Some(offset) = usize::try_from(index).ok().filter(|_| index < len) else {
        return -1;
    };
    // SAFETY: `items` and `len` are the slice of a live list or tuple from `scratch`, which
    // `refresh_scratch` rewrites whenever a helper changes a list.
    let item = unsafe { &*items.add(offset) };
    let Some((first, second)) = vm.pair(item) else {
        return -1;
    };
    match (native_word(first), native_word(second)) {
        (Some((first_ty, first)), Some((second_ty, second))) => {
            (scratch[Compiled::TEMP], scratch[Compiled::TEMP_LEN]) = (first, second);
            16 * type_tag(first_ty) + type_tag(second_ty)
        }
        _ => -1,
    }
}

/// Where a list or tuple iterator that a `zip` or `enumerate` draws from stands.
#[derive(Clone, Copy)]
struct SourceCursor {
    iterator: HeapId,
    sequence: HeapId,
    index: usize,
}

/// A number, bool or `None` as the type and word native code holds it as.
fn native_word(value: &Value) -> Option<(Ty, i64)> {
    match value {
        Value::Int(value) => Some((Ty::Int, *value)),
        Value::Float(value) => Some((Ty::Float, value.to_bits().cast_signed())),
        Value::Bool(value) => Some((Ty::Bool, i64::from(*value))),
        Value::None => Some((Ty::None, 0)),
        _ => None,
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

/// Calls attribute `name` of the module in `slots[slot]` with `count` unboxed arguments and
/// reports the result as [`dict_lookup`] does.
///
/// Returns -1 having called nothing unless the attribute is still a function
/// [`VM::module_function`] accepts; an error from a call is dropped, and the interpreter
/// raises it by making the call again.
extern "C" fn module_call(
    scratch: *mut i64,
    slot: i64,
    name: i64,
    count: i64,
    first_tag: i64,
    first: i64,
    second_tag: i64,
    second: i64,
) -> i64 {
    // SAFETY: native code passes the scratch pointer it was called with.
    let (vm, compiled, scratch) = unsafe { context(scratch) };
    let info = usize::try_from(slot).ok().and_then(|slot| compiled.slots.get(slot));
    let name = u16::try_from(name).map(StringId::from_index).ok();
    let (Some(info), Some(name)) = (info, name) else {
        return -1;
    };
    let Some(function) = vm.module_function_value(info.slot, vm.interns.get_str(name)) else {
        return -1;
    };
    if function == ModuleFunctions::Random(RandomFunctions::Random) && count == 0 {
        // The generator is seeded, so the draw cannot suspend; this skips the dispatch
        // that moves the generator out of the VM and back.
        let value = Value::Float(vm.random.module.rng().random());
        return vm.write_native(&value, scratch);
    }
    let args = match count {
        0 => ArgValues::Empty,
        1 => ArgValues::One(vm.native_value(compiled, scratch, first_tag, first, 0)),
        _ => ArgValues::Two(
            vm.native_value(compiled, scratch, first_tag, first, 0),
            vm.native_value(compiled, scratch, second_tag, second, 0),
        ),
    };
    match function.call(vm, args) {
        Ok(CallResult::Value(value)) => {
            let tag = vm.write_native(&value, scratch);
            value.drop_with(vm);
            tag
        }
        Ok(other) => {
            other.drop_with(vm);
            -1
        }
        Err(_) => -1,
    }
}

/// `list[index] = value` for the list in `slots[slot]` and a value native code holds unboxed.
///
/// Returns 0, or -1 having changed nothing when the interpreter must do the store.
extern "C" fn list_store(scratch: *mut i64, slot: i64, index: i64, tag: i64, bits: i64) -> i64 {
    // SAFETY: native code passes the scratch pointer it was called with.
    let (vm, compiled, scratch) = unsafe { context(scratch) };
    let info = usize::try_from(slot).ok().and_then(|slot| compiled.slots.get(slot));
    let Some(Value::Ref(id)) = info.and_then(|info| vm.slot_value(info.slot)) else {
        return -1;
    };
    let value = vm.native_value(compiled, scratch, tag, bits, 0);
    vm.store_item(*id, index, value)
}

/// Reads `slots[slot][outer][inner]` for native code, as [`dict_lookup`] reports a value.
extern "C" fn nested_item(scratch: *mut i64, slot: i64, outer: i64, inner: i64) -> i64 {
    // SAFETY: native code passes the scratch pointer it was called with.
    let (vm, compiled, scratch) = unsafe { context(scratch) };
    let item = vm
        .nested_row(compiled, slot, outer)
        .and_then(|row| vm.sequence_items(row))
        .and_then(|items| item_at(items, inner));
    match item {
        Some(item) => vm.write_native(item, scratch),
        None => -1,
    }
}

/// `slots[slot][outer][inner] = value`, with the results of [`list_store`].
extern "C" fn nested_store(scratch: *mut i64, slot: i64, outer: i64, inner: i64, tag: i64, bits: i64) -> i64 {
    // SAFETY: native code passes the scratch pointer it was called with.
    let (vm, compiled, scratch) = unsafe { context(scratch) };
    let Some(row) = vm.nested_row(compiled, slot, outer) else {
        return -1;
    };
    let value = vm.native_value(compiled, scratch, tag, bits, 0);
    vm.store_item(row, inner, value)
}

/// The instruction sequence native code emits for a module function, if it has one.
fn intrinsic(function: ModuleFunctions) -> Option<Intrinsic> {
    match function {
        ModuleFunctions::Random(RandomFunctions::Random) => Some(Intrinsic::Random),
        ModuleFunctions::Math(MathFunctions::Sqrt) => Some(Intrinsic::Sqrt),
        ModuleFunctions::Math(MathFunctions::Fabs) => Some(Intrinsic::Fabs),
        ModuleFunctions::Math(MathFunctions::Floor) => Some(Intrinsic::Floor),
        ModuleFunctions::Math(MathFunctions::Ceil) => Some(Intrinsic::Ceil),
        ModuleFunctions::Math(MathFunctions::Trunc) => Some(Intrinsic::Trunc),
        _ => None,
    }
}

/// Draws `random.random()` for native code, which has checked that the name still means the
/// bundled module: the float's bits go to `TEMP`.
///
/// Returns -1 with nothing drawn when the generator is not seeded, since seeding can suspend.
extern "C" fn random_next(scratch: *mut i64) -> i64 {
    // SAFETY: native code passes the scratch pointer it was called with.
    let (vm, _, scratch) = unsafe { context(scratch) };
    if RandomTarget::Global.is_seeded(vm) {
        scratch[Compiled::TEMP] = vm.random.module.rng().random().to_bits().cast_signed();
        0
    } else {
        -1
    }
}

/// The result type of a module function native code calls with unboxed numbers, and whether
/// it has no effect. These take at most two positional numbers and never suspend.
fn native_module_function(function: ModuleFunctions) -> Option<(Ty, bool)> {
    match function {
        ModuleFunctions::Random(RandomFunctions::Random) => Some((Ty::Float, false)),
        ModuleFunctions::Math(MathFunctions::Floor | MathFunctions::Ceil | MathFunctions::Trunc) => {
            Some((Ty::Int, true))
        }
        ModuleFunctions::Math(
            MathFunctions::Sqrt
            | MathFunctions::Cbrt
            | MathFunctions::Pow
            | MathFunctions::Exp
            | MathFunctions::Exp2
            | MathFunctions::Expm1
            | MathFunctions::Log
            | MathFunctions::Log1p
            | MathFunctions::Log2
            | MathFunctions::Log10
            | MathFunctions::Fabs
            | MathFunctions::Sin
            | MathFunctions::Cos
            | MathFunctions::Tan
            | MathFunctions::Asin
            | MathFunctions::Acos
            | MathFunctions::Atan
            | MathFunctions::Atan2
            | MathFunctions::Sinh
            | MathFunctions::Cosh
            | MathFunctions::Tanh
            | MathFunctions::Hypot
            | MathFunctions::Fmod
            | MathFunctions::Degrees
            | MathFunctions::Radians
            | MathFunctions::Copysign,
        ) => Some((Ty::Float, true)),
        _ => None,
    }
}

/// Item `index` of a list or tuple's items; negative indexes count from the end.
fn item_at(items: &[Value], index: i64) -> Option<&Value> {
    let len = i64::try_from(items.len()).ok()?;
    let index = if index < 0 { index + len } else { index };
    usize::try_from(index).ok().and_then(|index| items.get(index))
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

impl VM<'_> {
    /// Performs one site, returning its `SITE_*` status.
    ///
    /// `ptr` is the scratch array of the native call; no reference to its words is held while
    /// Python code may run, since [`Self::jit_sync_globals`] reads them then.
    fn site(&mut self, ptr: *mut i64, compiled: &Compiled, site: &Site) -> i64 {
        // SAFETY: native code passed the scratch pointer it was called with.
        let (_, scratch) = unsafe { unit(ptr) };
        match site.action {
            Action::Unbox => self.site_unbox(site, scratch),
            Action::Drop => {
                self.pop().drop_with(self);
                SITE_DONE
            }
            Action::Store(slot) => {
                let value = self.site_operand(compiled, site, scratch);
                self.store_slot(compiled.slots[slot].slot, value);
                SITE_DONE
            }
            Action::Pin(above) => {
                let value = self.site_operand(compiled, site, scratch);
                let at = self.stack.len() - above;
                self.stack.insert(at, value);
                SITE_DONE
            }
            Action::Step { .. } | Action::ForIter | Action::Truth { .. } => self.site_run(ptr, compiled, site),
        }
    }

    /// The list or tuple iterators the `zip` or `enumerate` at `id` draws from, each as the
    /// iterator, its sequence and its index, and an `enumerate`'s count: a `zip` of two such
    /// iterators or an `enumerate` of one with an `int` count.
    fn lazy_sources(&self, id: HeapId) -> Option<([Option<SourceCursor>; 2], Option<i64>)> {
        let HeapData::Itertools(iter) = self.heap.get(id) else {
            return None;
        };
        match iter {
            ItertoolsIter::Zip(zip) => {
                let [first, second] = zip.native_sources() else {
                    return None;
                };
                Some((
                    [Some(self.source_cursor(first)?), Some(self.source_cursor(second)?)],
                    None,
                ))
            }
            ItertoolsIter::Enumerate(enumerate) => {
                let (source, index) = enumerate.native_state();
                let Value::Int(index) = *index else {
                    return None;
                };
                Some(([Some(self.source_cursor(source)?), None], Some(index)))
            }
            _ => None,
        }
    }

    /// Where a list or tuple iterator stands.
    fn source_cursor(&self, source: &Value) -> Option<SourceCursor> {
        let Value::Ref(iterator) = *source else {
            return None;
        };
        let (sequence, index) = match self.heap.get(iterator) {
            HeapData::ListIterator(iter) => (iter.list_id(), iter.native_index()),
            HeapData::TupleIterator(iter) => iter.native_state(),
            _ => return None,
        };
        Some(SourceCursor {
            iterator,
            sequence,
            index,
        })
    }

    /// What native code iterates for the `zip` or `enumerate` at `id`: its next pair must be
    /// numbers, bools or `None`, read from sources that are not spent.
    fn lazy_iterating(&self, id: HeapId) -> Iterating {
        let Some((sources, count)) = self.lazy_sources(id) else {
            return Iterating::Other;
        };
        let next = |source: Option<SourceCursor>| {
            let source = source?;
            native_word(self.sequence_items(source.sequence)?.get(source.index)?).map(|(ty, _)| ty)
        };
        match (next(sources[0]), next(sources[1]), count) {
            (Some(first), Some(second), None) => Iterating::Lazy(first, second),
            (Some(item), None, Some(count)) if count < i64::MAX => Iterating::Counted(item),
            _ => Iterating::Other,
        }
    }

    /// The `zip` or `enumerate` a region compiled for one iterates, with its sources.
    fn region_lazy(&self, compiled: &Compiled) -> Option<(HeapId, [Option<SourceCursor>; 2], Option<i64>)> {
        if !matches!(compiled.iterator, Iterating::Lazy(..) | Iterating::Counted(_)) {
            return None;
        }
        let Some(Value::Ref(id)) = self.jit.bottom.checked_sub(1).and_then(|top| self.stack.get(top)) else {
            return None;
        };
        let (sources, count) = self.lazy_sources(*id)?;
        Some((*id, sources, count))
    }

    /// Writes the [`Compiled::LAZY`] words: the items and length of each source, and with
    /// `indexes` where each iterator stands and an `enumerate`'s count. A source that is
    /// gone gets a length of 0, so native code leaves at its next step.
    fn load_lazy(&self, compiled: &Compiled, scratch: &mut [i64], indexes: bool) {
        if !matches!(compiled.iterator, Iterating::Lazy(..) | Iterating::Counted(_)) {
            return;
        }
        let lazy = self.region_lazy(compiled);
        for which in 0..2 {
            let base = Compiled::LAZY + 3 * which;
            let source = lazy.and_then(|(_, sources, _)| sources[which]);
            let words = source.and_then(|source| self.items_words(source.sequence));
            (scratch[base], scratch[base + 1]) = words.unwrap_or((0, 0));
            if indexes {
                scratch[base + 2] = source.map_or(0, |source| i64::try_from(source.index).unwrap_or(i64::MAX));
            }
        }
        if let (true, Some((_, _, Some(count)))) = (indexes, lazy) {
            scratch[Compiled::LAZY + 5] = count;
        }
    }

    /// Moves the sources of the region's `zip` or `enumerate`, and an `enumerate`'s count, to
    /// where native code advanced them in the [`Compiled::LAZY`] words.
    fn flush_lazy(&mut self, compiled: &Compiled, scratch: &[i64]) {
        let Some((id, sources, count)) = self.region_lazy(compiled) else {
            return;
        };
        for (which, source) in sources.into_iter().enumerate() {
            if let (Some(source), Ok(index)) = (source, usize::try_from(scratch[Compiled::LAZY + 3 * which + 2])) {
                self.set_source_index(source.iterator, index);
            }
        }
        if count.is_some()
            && let HeapReadOutput::Itertools(iter) = self.heap.read(id)
            && let ItertoolsIter::Enumerate(enumerate) = iter.get_mut(self.heap)
        {
            enumerate.set_native_index(scratch[Compiled::LAZY + 5]);
        }
    }

    /// The address and count of the items of a list, tuple or named tuple; a list's address
    /// is its buffer's, which native code appends numbers into.
    fn items_words(&self, id: HeapId) -> Option<(i64, i64)> {
        match self.heap.get(id) {
            HeapData::List(list) => {
                let (items, len, _) = list.native_buffer();
                Some((
                    items.expose_provenance().cast_signed() as i64,
                    i64::try_from(len).unwrap_or(0),
                ))
            }
            _ => self.sequence_items(id).map(slice_words),
        }
    }

    /// Moves a list or tuple iterator to `index`.
    fn set_source_index(&mut self, iterator: HeapId, index: usize) {
        match self.heap.read(iterator) {
            HeapReadOutput::ListIterator(iter) => iter.get_mut(self.heap).set_native_index(index),
            HeapReadOutput::TupleIterator(iter) => iter.get_mut(self.heap).set_native_index(index),
            _ => {}
        }
    }

    /// The two items of a list or tuple of length two.
    fn pair<'a>(&'a self, value: &Value) -> Option<(&'a Value, &'a Value)> {
        let Value::Ref(id) = value else {
            return None;
        };
        match self.sequence_items(*id)? {
            [first, second] => Some((first, second)),
            _ => None,
        }
    }

    /// The types of a pair's items, when both are numbers, bools or `None`.
    fn pair_types(&self, value: &Value) -> Option<(Ty, Ty)> {
        let (first, second) = self.pair(value)?;
        match (self.native_type(first)?, self.native_type(second)?) {
            (Ty::Str | Ty::Strs, _) | (_, Ty::Str | Ty::Strs) => None,
            types => Some(types),
        }
    }

    /// The function that is attribute `name` of the module in `slot`, if native code may call
    /// it now: one of [`Self::module_function`], and for `random` only once it is seeded,
    /// since seeding can suspend for host entropy.
    fn module_function_value(&self, slot: SlotRef, name: &str) -> Option<ModuleFunctions> {
        let Some(Value::Ref(id)) = self.slot_value(slot) else {
            return None;
        };
        let HeapData::Module(module) = self.heap.get(*id) else {
            return None;
        };
        let Some(Value::ModuleFunction(function)) = module.peek_attr(name, self) else {
            return None;
        };
        let callable = match function {
            ModuleFunctions::Random(RandomFunctions::Random) => RandomTarget::Global.is_seeded(self),
            ModuleFunctions::Math(_) => true,
            _ => false,
        };
        (callable && native_module_function(*function).is_some()).then_some(*function)
    }

    /// The result type of attribute `name` of the module in `slot` when native code can call
    /// it, and whether the call has no effect.
    fn module_function(&self, slot: SlotRef, name: &str) -> Option<(Ty, bool)> {
        let Some(Value::Ref(id)) = self.slot_value(slot) else {
            return None;
        };
        let HeapData::Module(module) = self.heap.get(*id) else {
            return None;
        };
        match module.peek_attr(name, self) {
            Some(Value::ModuleFunction(function)) => native_module_function(*function),
            _ => None,
        }
    }

    /// The list or tuple that is item `outer` of the sequence in `slots[slot]`.
    fn nested_row(&self, compiled: &Compiled, slot: i64, outer: i64) -> Option<HeapId> {
        let info = usize::try_from(slot).ok().and_then(|slot| compiled.slots.get(slot))?;
        let Some(Value::Ref(id)) = self.slot_value(info.slot) else {
            return None;
        };
        match item_at(self.sequence_items(*id)?, outer) {
            Some(Value::Ref(row)) => Some(*row),
            _ => None,
        }
    }

    /// `list[index] = value` for an unboxed value; -1 having changed nothing when `id` is not
    /// a list or the index is out of range.
    fn store_item(&mut self, id: HeapId, index: i64, value: Value) -> i64 {
        let HeapReadOutput::List(mut list) = self.heap.read(id) else {
            return -1;
        };
        match list.py_setitem(Value::Int(index), value, self) {
            Ok(()) => 0,
            Err(_) => -1,
        }
    }

    /// The one operand of a site, taken off the stack or built from the scratch words.
    fn site_operand(&mut self, compiled: &Compiled, site: &Site, scratch: &[i64]) -> Value {
        match site.operands.first() {
            Some(Materialize::OnStack) => self.pop(),
            Some(shape) => {
                let mut words = scratch[Compiled::EXIT_STACK..].iter().copied();
                self.materialize(compiled, scratch, shape, &mut words)
            }
            None => Value::None,
        }
    }

    /// [`Action::Unbox`]: moves an object to the scratch words if it has the wanted type.
    fn site_unbox(&mut self, site: &Site, scratch: &mut [i64]) -> i64 {
        let on_stack = matches!(site.operands.first(), Some(Materialize::OnStack));
        let value = match site.operands.first() {
            Some(Materialize::OnStack) => self.stack.last(),
            Some(Materialize::Slot(slot)) => self.slot_value(*slot),
            _ => None,
        };
        let (Some(value), Some(Some(ty))) = (value, site.results.first()) else {
            return SITE_REFUSED;
        };
        // A bool is not unboxed as an int: `True + 1` is the interpreter's to get right.
        if self.native_type(value) != Some(*ty) || self.write_native(value, scratch) != type_tag(*ty) {
            return SITE_REFUSED;
        }
        scratch[Compiled::EXIT_STACK] = scratch[Compiled::TEMP];
        scratch[Compiled::EXIT_STACK + 1] = scratch[Compiled::TEMP_LEN];
        if on_stack {
            // `write_native` pinned or copied a string, so the bytes outlive this value.
            self.pop().drop_with(self);
        }
        SITE_DONE
    }

    /// A site that may run Python code: a bytecode instruction, an iterator step or a truth test.
    fn site_run(&mut self, ptr: *mut i64, compiled: &Compiled, site: &Site) -> i64 {
        // These sites do the interpreter's work, so they share its countdown to the checkpoint
        // that polls the limits and the collector. Nothing is in flight here: every value
        // native code holds is unboxed or kept alive by a slot, the stack or the arena.
        self.dispatch_countdown = self.dispatch_countdown.wrapping_sub(1);
        if self.dispatch_countdown == 0 {
            self.instruction_ip = site.ip;
            let check_limits = self.heap.tracker().has_memory_time_limit();
            let poll_print = self.print_writer.wants_poll();
            if self.dispatch_checkpoint(check_limits, poll_print).is_err() {
                // The dispatch loop finds the same error at once and raises it from there.
                self.dispatch_countdown = 1;
                return SITE_REFUSED;
            }
        }
        let layout = matches!(site.action, Action::Step { layout: true, .. } | Action::ForIter);
        // An iterator can be a builtin bound to a list, as in `iter(items.pop, None)`.
        let mutates = matches!(site.action, Action::Step { mutates: true, .. } | Action::ForIter);
        let is_on_stack = |shape: &&Materialize| matches!(shape, Materialize::OnStack);
        if matches!(site.action, Action::Step { .. }) {
            if self.reads_namespace(site) {
                return SITE_REFUSED;
            }
            // SAFETY: as in `site`; the words are not used once the instruction starts.
            let (_, scratch) = unsafe { unit(ptr) };
            self.push_operands(compiled, site, scratch, layout);
        } else if layout {
            self.expand(&site.below);
        }
        // Where the stack ends once the operands are gone.
        let floor = self.jit.bottom
            + if layout {
                site.below.len()
            } else {
                site.below.iter().filter(is_on_stack).count()
            };
        let region_iterator = self.stack.len() == self.jit.bottom;
        self.jit.scratch = ptr.expose_provenance();
        self.jit.synced = false;
        let result = match site.action {
            Action::ForIter => self.site_for_iter(site.ip),
            Action::Truth { keep } => self.site_truth(compiled, site, ptr, keep),
            _ => self.step(site.ip),
        };
        self.jit.scratch = 0;
        let ran_code = mem::take(&mut self.jit.synced);
        // SAFETY: as in `site`; whatever ran has returned.
        let (_, scratch) = unsafe { unit(ptr) };
        let result = match result {
            Ok(Stepped::Done) if layout => {
                self.compact(&site.below);
                self.typed_results(site, scratch)
            }
            Ok(Stepped::Done) => self.typed_results(site, scratch),
            Ok(Stepped::Exhausted(target)) if region_iterator => Stepped::Left(Outcome::Resume(target)),
            Ok(Stepped::Exhausted(target)) => {
                self.compact(&site.below[..site.below.len() - 1]);
                Stepped::Exhausted(target)
            }
            Ok(other) => other,
            Err(error) => {
                for value in self.stack.drain(floor..) {
                    value.drop_with(self.heap);
                }
                Stepped::Left(Outcome::Raise(Box::new(error)))
            }
        };
        let mut continues = !matches!(result, Stepped::Left(_));
        if continues && ran_code && !self.refill_globals(compiled, scratch) {
            // The globals are now ahead of native code: keep them, and do not carry on.
            for (index, info) in compiled.slots.iter().enumerate().take(64) {
                if matches!(info.slot, SlotRef::Global(_)) {
                    scratch[Compiled::KEEP] |= 1 << index;
                }
            }
            continues = false;
        }
        match result {
            Stepped::Left(outcome) => {
                self.jit.expanded = layout && !matches!(outcome, Outcome::Resume(_));
                self.jit.outcome = Some(outcome);
                SITE_LEFT
            }
            Stepped::Truth(truth) if !continues => {
                let ip = self.finish_jump(compiled, site, scratch, truth);
                self.jit.outcome = Some(Outcome::Resume(ip));
                SITE_LEFT
            }
            Stepped::Exhausted(target) if !continues => {
                self.jit.outcome = Some(Outcome::Resume(target));
                SITE_LEFT
            }
            Stepped::Done if !continues => {
                self.jit.outcome = Some(Outcome::Resume(self.current_frame.ip));
                SITE_LEFT
            }
            Stepped::Done => {
                if mutates || ran_code {
                    self.refresh_scratch(compiled, scratch);
                }
                SITE_DONE
            }
            Stepped::Truth(truth) => {
                scratch[Compiled::EXIT_STACK] = i64::from(truth);
                if ran_code {
                    self.refresh_scratch(compiled, scratch);
                }
                SITE_DONE
            }
            Stepped::Exhausted(_) => {
                self.refresh_scratch(compiled, scratch);
                SITE_EXHAUSTED
            }
        }
    }

    /// Moves the results a site wants unboxed from the stack to the scratch words. If one
    /// has another type they all stay on the stack and the frame resumes after the instruction.
    fn typed_results(&mut self, site: &Site, scratch: &mut [i64]) -> Stepped {
        if site.results.iter().all(Option::is_none) {
            return Stepped::Done;
        }
        let leave = Stepped::Left(Outcome::Resume(self.current_frame.ip));
        let Some(start) = self.stack.len().checked_sub(site.results.len()) else {
            return leave;
        };
        let typed = |index: usize| site.results[index].map(|ty| (index, ty));
        if (0..site.results.len())
            .filter_map(typed)
            .any(|(index, ty)| self.native_type(&self.stack[start + index]) != Some(ty))
        {
            return leave;
        }
        for (index, ty) in (0..site.results.len()).filter_map(typed) {
            // Fails only when the arena cannot pin or copy a string.
            if self.write_native(&self.stack[start + index], scratch) != type_tag(ty) {
                return leave;
            }
            let word = Compiled::EXIT_STACK + 2 * index;
            scratch[word] = scratch[Compiled::TEMP];
            scratch[word + 1] = scratch[Compiled::TEMP_LEN];
        }
        // Move the results that stay down, in order, then drop the unboxed ones above them.
        let mut kept = start;
        for (index, result) in site.results.iter().enumerate() {
            if result.is_none() {
                self.stack.swap(kept, start + index);
                kept += 1;
            }
        }
        for value in self.stack.drain(kept..) {
            value.drop_with(self.heap);
        }
        Stepped::Done
    }

    /// Whether the site calls a builtin that reads the frame's variables, which native code
    /// holds in registers: `locals()`, `eval()` or `exec()`.
    fn reads_namespace(&self, site: &Site) -> bool {
        let reads = |builtin| {
            matches!(
                builtin,
                BuiltinsFunctions::Locals | BuiltinsFunctions::Eval | BuiltinsFunctions::Exec
            )
        };
        let bytecode = self.current_frame.bytecode;
        match Opcode::from_repr(bytecode[site.ip]) {
            Some(Opcode::CallBuiltinFunction) => BuiltinsFunctions::from_repr(bytecode[site.ip + 1]).is_some_and(reads),
            Some(Opcode::CallFunction | Opcode::CallFunctionKw) => {
                let on_stack = site
                    .operands
                    .iter()
                    .filter(|shape| matches!(shape, Materialize::OnStack))
                    .count();
                let callee = match site.operands.first() {
                    Some(Materialize::OnStack) => self.stack.get(self.stack.len() - on_stack),
                    Some(Materialize::Global(slot)) => self.globals.get(usize::from(*slot)),
                    Some(Materialize::Slot(slot)) => self.slot_value(*slot),
                    _ => None,
                };
                matches!(callee, Some(Value::Builtin(Builtins::Function(builtin))) if reads(*builtin))
            }
            _ => false,
        }
    }

    /// Puts the operands of a step on the stack in the interpreter's order: the ones already
    /// there stay, the rest are built from the scratch words. With `layout`, the stack below
    /// them gets the interpreter's shape first.
    fn push_operands(&mut self, compiled: &Compiled, site: &Site, scratch: &[i64], layout: bool) {
        let on_stack = site
            .operands
            .iter()
            .filter(|shape| matches!(shape, Materialize::OnStack))
            .count();
        let below_ready = !layout || site.below.iter().all(|shape| matches!(shape, Materialize::OnStack));
        if on_stack == site.operands.len() && below_ready {
            return;
        }
        // Operands already on the stack below every other operand can stay where they are.
        let settled = if below_ready {
            site.operands
                .iter()
                .take_while(|shape| matches!(shape, Materialize::OnStack))
                .count()
        } else {
            0
        };
        let mut words = scratch[Compiled::EXIT_STACK..].iter().copied();
        let simple = |shape: &Materialize| !matches!(shape, Materialize::Method(_) | Materialize::StrsIter);
        if below_ready && site.operands.iter().all(simple) {
            // Build the rest above the ones on the stack, then move each down to its place.
            let first = self.stack.len() - (on_stack - settled);
            for (at, shape) in (first..).zip(&site.operands[settled..]) {
                if !matches!(shape, Materialize::OnStack) {
                    let value = self.materialize(compiled, scratch, shape, &mut words);
                    self.push(value);
                    let top = self.stack.len() - 1;
                    self.stack[at..=top].rotate_right(1);
                }
            }
            return;
        }
        let at = self.stack.len() - (on_stack - settled);
        let taken: SmallVec<[Value; 8]> = self.stack.drain(at..).collect();
        let mut taken = taken.into_iter();
        if layout {
            self.expand(&site.below);
        }
        for shape in &site.operands[settled..] {
            if matches!(shape, Materialize::OnStack) {
                if let Some(value) = taken.next() {
                    self.push(value);
                }
            } else {
                let value = self.materialize(compiled, scratch, shape, &mut words);
                self.push_shape(value, shape);
            }
        }
    }

    /// Gives the stack above the native frame's entry length one entry per value of `below`,
    /// as the interpreter has: `Undefined` stands in for each value native code still holds.
    /// A frame pushed above them then has the stack it expects.
    fn expand(&mut self, below: &[Materialize]) {
        if below.iter().all(|shape| matches!(shape, Materialize::OnStack)) {
            return;
        }
        let existing: SmallVec<[Value; 8]> = self.stack.drain(self.jit.bottom..).collect();
        let mut existing = existing.into_iter();
        for shape in below {
            let value = match shape {
                Materialize::OnStack => existing.next().unwrap_or(Value::Undefined),
                _ => Value::Undefined,
            };
            self.push(value);
        }
        self.stack.extend(existing);
    }

    /// Undoes [`Self::expand`], keeping what is above the entries of `below`.
    fn compact(&mut self, below: &[Materialize]) {
        if below.iter().all(|shape| matches!(shape, Materialize::OnStack)) {
            return;
        }
        let entries: SmallVec<[Value; 8]> = self.stack.drain(self.jit.bottom..).collect();
        for (index, value) in entries.into_iter().enumerate() {
            if below
                .get(index)
                .is_none_or(|shape| matches!(shape, Materialize::OnStack))
            {
                self.push(value);
            }
        }
    }

    /// [`Action::ForIter`]: advances the iterator on top of the stack as `ForIter` does.
    fn site_for_iter(&mut self, ip: usize) -> RunResult<Stepped> {
        self.instruction_ip = ip;
        self.current_frame.ip = ip + 1;
        let offset = self.current_frame.fetch_i16();
        let Value::Ref(heap_id) = *self.peek() else {
            return Err(RunError::internal("ForIter: expected iterator ref on stack"));
        };
        let stack_base = self.stack.len();
        // Bound first: the iterator's reader must be released before an arm drops the iterator.
        let result = PyValue::from_heap(heap_id, self.heap).py_next(self);
        match result {
            Ok(Some(CallResult::Value(item))) => {
                self.push(item);
                Ok(Stepped::Done)
            }
            Ok(Some(call)) => {
                let result = self.catch_deferred_iteration(call, stack_base)?;
                Ok(self.stepped(result))
            }
            Err(error) if !error.is_stop_iteration() => Err(error),
            Ok(None) | Err(_) => {
                self.pop().drop_with(self);
                let target = self
                    .current_frame
                    .ip
                    .checked_add_signed(offset.into())
                    .expect("jump resulted in negative or overflowing IP");
                Ok(Stepped::Exhausted(target))
            }
        }
    }

    /// [`Action::Truth`]: the truth of the operand, as a conditional jump computes it.
    fn site_truth(&mut self, compiled: &Compiled, site: &Site, ptr: *mut i64, keep: bool) -> RunResult<Stepped> {
        self.instruction_ip = site.ip;
        let truth = if matches!(site.operands.first(), Some(Materialize::OnStack)) {
            let truth = self.peek_truth_sync()?;
            if !keep {
                self.pop().drop_with(self);
            }
            truth
        } else {
            // SAFETY: as in `site`; the words are not used once the value is built.
            let (_, scratch) = unsafe { unit(ptr) };
            let this = self;
            let value = this.site_operand(compiled, site, scratch);
            defer_drop!(value, this);
            value.py_bool_sync(this)?
        };
        Ok(Stepped::Truth(truth))
    }

    /// Completes the conditional jump of an [`Action::Truth`] site that native code cannot
    /// carry on from, returning where the frame resumes.
    fn finish_jump(&mut self, compiled: &Compiled, site: &Site, scratch: &[i64], truth: bool) -> usize {
        self.current_frame.ip = site.ip + 1;
        let offset = self.current_frame.fetch_i16();
        let opcode = Opcode::from_repr(self.current_frame.bytecode[site.ip]);
        let jump = truth == matches!(opcode, Some(Opcode::JumpIfTrue | Opcode::JumpIfTrueOrPop));
        let on_stack = matches!(site.operands.first(), Some(Materialize::OnStack));
        let stays = jump && matches!(opcode, Some(Opcode::JumpIfTrueOrPop | Opcode::JumpIfFalseOrPop));
        match (on_stack, stays) {
            // `site_truth` left it there only for the `OrPop` forms.
            (true, false) if matches!(site.action, Action::Truth { keep: true }) => self.pop().drop_with(self),
            (false, true) => {
                let value = self.site_operand(compiled, site, scratch);
                self.push(value);
            }
            _ => {}
        }
        if jump {
            self.current_frame
                .ip
                .checked_add_signed(offset.into())
                .expect("jump resulted in negative or overflowing IP")
        } else {
            self.current_frame.ip
        }
    }

    /// What native code does about the result of a call the interpreter would dispatch on.
    fn stepped(&mut self, result: CallResult) -> Stepped {
        match result {
            CallResult::Value(value) => {
                self.push(value);
                Stepped::Done
            }
            CallResult::FramePushed | CallResult::CallerRestored => Stepped::Left(Outcome::Transferred),
            other => Stepped::Left(Outcome::Suspend(Box::new(other))),
        }
    }

    /// Runs the instruction at `ip` on the operands on the stack, as the dispatch loop does.
    ///
    /// Each arm repeats the loop's own, for the instructions `step_effect` lists.
    fn step(&mut self, ip: usize) -> RunResult<Stepped> {
        self.instruction_ip = ip;
        self.current_frame.ip = ip + 1;
        let opcode = Opcode::from_repr(self.current_frame.bytecode[ip]).expect("invalid opcode in bytecode");
        let call = match opcode {
            Opcode::Pop => {
                self.pop().drop_with(self);
                return Ok(Stepped::Done);
            }
            Opcode::Dup => {
                let value = self.peek().clone_with_heap(self.heap);
                self.push(value);
                return Ok(Stepped::Done);
            }
            Opcode::Dup2 => {
                let len = self.stack.len();
                let first = self.stack[len - 2].clone_with_heap(self.heap);
                let second = self.stack[len - 1].clone_with_heap(self.heap);
                self.push(first);
                self.push(second);
                return Ok(Stepped::Done);
            }
            Opcode::Rot2 => {
                let len = self.stack.len();
                self.stack.swap(len - 1, len - 2);
                return Ok(Stepped::Done);
            }
            Opcode::Rot3 => {
                let len = self.stack.len();
                self.stack[len - 3..].rotate_right(1);
                return Ok(Stepped::Done);
            }
            Opcode::BinaryAdd => self.binary_add().map(|()| None),
            Opcode::BinarySub => self.binary_sub().map(|()| None),
            Opcode::BinaryMul => self.binary_mult().map(|()| None),
            Opcode::BinaryDiv | Opcode::InplaceDiv => self.binary_div().map(|()| None),
            Opcode::BinaryFloorDiv | Opcode::InplaceFloorDiv => self.binary_floordiv().map(|()| None),
            Opcode::BinaryMod | Opcode::InplaceMod => self.binary_mod().map(|()| None),
            Opcode::BinaryPow | Opcode::InplacePow => self.binary_pow().map(|()| None),
            Opcode::BinaryAnd => self.binary_and().map(|()| None),
            Opcode::BinaryOr => self.binary_or().map(|()| None),
            Opcode::BinaryXor => self.binary_xor().map(|()| None),
            Opcode::BinaryLShift | Opcode::InplaceLShift => self.binary_lshift().map(|()| None),
            Opcode::BinaryRShift | Opcode::InplaceRShift => self.binary_rshift().map(|()| None),
            Opcode::BinaryMatMul => self.binary_matmul().map(|()| None),
            Opcode::InplaceAdd => self.inplace_add().map(|()| None),
            Opcode::InplaceSub => self.inplace_sub().map(|()| None),
            Opcode::InplaceMul => self.inplace_mult().map(|()| None),
            Opcode::InplaceAnd => self.inplace_and().map(|()| None),
            Opcode::InplaceOr => self.inplace_or().map(|()| None),
            Opcode::InplaceXor => self.inplace_xor().map(|()| None),
            Opcode::CompareEq => self.compare_eq().map(|()| None),
            Opcode::CompareNe => self.compare_ne().map(Some),
            Opcode::CompareLt => self.compare_lt().map(|()| None),
            Opcode::CompareLe => self.compare_le().map(|()| None),
            Opcode::CompareGt => self.compare_gt().map(|()| None),
            Opcode::CompareGe => self.compare_ge().map(|()| None),
            Opcode::CompareIs => self.compare_is().map(|()| None),
            Opcode::CompareIsNot => self.compare_is_not().map(|()| None),
            Opcode::CompareIn => self.compare_membership(false).map(Some),
            Opcode::CompareNotIn => self.compare_membership(true).map(Some),
            Opcode::ToBool => {
                let value = self.pop();
                let result = value.py_bool(self);
                value.drop_with(self);
                result.map(Some)
            }
            Opcode::UnaryNot => {
                let value = self.peek_truth_sync()?;
                self.pop().drop_with(self);
                self.push(Value::Bool(!value));
                Ok(None)
            }
            Opcode::UnaryNeg => self.unary_neg().map(|()| None),
            Opcode::UnaryPos => self.unary_pos().map(|()| None),
            Opcode::UnaryInvert => self.unary_invert().map(|()| None),
            Opcode::BuildList => {
                let count = usize::from(self.current_frame.fetch_u16());
                self.build_list(count);
                Ok(None)
            }
            Opcode::BuildTuple => {
                let count = usize::from(self.current_frame.fetch_u16());
                self.build_tuple(count);
                Ok(None)
            }
            Opcode::BuildDict => {
                let count = usize::from(self.current_frame.fetch_u16());
                self.build_dict(count).map(|()| None)
            }
            Opcode::BuildSet => {
                let count = usize::from(self.current_frame.fetch_u16());
                self.build_set(count).map(|()| None)
            }
            Opcode::FormatValue => {
                let flags = self.current_frame.fetch_u8();
                self.format_value(flags).map(|()| None)
            }
            Opcode::BuildFString => {
                let count = usize::from(self.current_frame.fetch_u16());
                self.build_fstring(count).map(|()| None)
            }
            Opcode::BuildSlice => self.build_slice().map(|()| None),
            Opcode::ListAppend => {
                let depth = usize::from(self.current_frame.fetch_u8());
                self.list_append(depth).map(|()| None)
            }
            Opcode::SetAdd => {
                let depth = usize::from(self.current_frame.fetch_u8());
                self.set_add(depth).map(|()| None)
            }
            Opcode::DictSetItem => {
                let depth = usize::from(self.current_frame.fetch_u8());
                self.dict_set_item(depth).map(|()| None)
            }
            Opcode::BinarySubscr => {
                let index = self.pop();
                let obj = self.pop();
                let result = obj.py_getitem(&index, self);
                obj.drop_with(self);
                index.drop_with(self);
                result.map(|value| Some(CallResult::Value(value)))
            }
            Opcode::StoreSubscr => {
                let index = self.pop();
                let mut obj = self.pop();
                let value = self.pop();
                let result = obj.py_setitem(index, value, self);
                obj.drop_with(self);
                result.map(|()| None)
            }
            Opcode::DeleteSubscr => {
                let index = self.pop();
                let obj = self.pop();
                let result = obj.py_delitem(index, self);
                obj.drop_with(self);
                result.map(|()| None)
            }
            Opcode::UnpackSequence => {
                let count = usize::from(self.current_frame.fetch_u8());
                self.unpack_sequence(count).map(|()| None)
            }
            Opcode::UnpackEx => {
                let (before, after) = self.current_frame.fetch_u8_u8();
                self.unpack_ex(usize::from(before), usize::from(after)).map(|()| None)
            }
            Opcode::GetIter => {
                let value = self.pop();
                value.into_py_iter(self).map(Some)
            }
            Opcode::PrepareCallAttr => {
                let name = StringId::from_index(self.current_frame.fetch_u16());
                if self.try_prepare_call_attr(name) {
                    Ok(None)
                } else {
                    self.prepare_dynamic_call_attr(name).map(Some)
                }
            }
            Opcode::LoadAttr => {
                let name = StringId::from_index(self.current_frame.fetch_u16());
                self.load_attr(name).map(Some)
            }
            Opcode::StoreAttr => {
                let name = StringId::from_index(self.current_frame.fetch_u16());
                return match self.store_attr(name)? {
                    CallResult::Value(value) => {
                        value.drop_with(self);
                        Ok(Stepped::Done)
                    }
                    CallResult::FramePushed => {
                        self.current_frame_mut().result = FrameResult::Discard;
                        Ok(Stepped::Left(Outcome::Transferred))
                    }
                    other => Err(self.unsupported_call_result(other)),
                };
            }
            Opcode::LoadGlobalCallable => {
                let (slot, name) = self.current_frame.fetch_u16_u16();
                self.load_global_callable(slot, StringId::from_index(name))
                    .map(|()| None)
            }
            Opcode::CallFunction => {
                let args = usize::from(self.current_frame.fetch_u8());
                self.exec_call_function(args).map(Some)
            }
            Opcode::CallBuiltinFunction => {
                let (builtin, args) = self.current_frame.fetch_u8_u8();
                self.exec_call_builtin_function(builtin, usize::from(args)).map(Some)
            }
            Opcode::CallBuiltinType => {
                let (type_id, args) = self.current_frame.fetch_u8_u8();
                self.exec_call_builtin_type(type_id, usize::from(args)).map(Some)
            }
            Opcode::CallFunctionKw => {
                let (pos, kw) = self.current_frame.fetch_u8_u8();
                self.exec_call_function_kw(usize::from(pos), usize::from(kw)).map(Some)
            }
            Opcode::CallAttr => {
                let (name, args) = self.current_frame.fetch_u16_u8();
                self.exec_call_attr(StringId::from_index(name), usize::from(args))
                    .map(Some)
            }
            Opcode::CallAttrKw | Opcode::CallPreparedAttr => {
                let (name, pos, kw) = self.current_frame.fetch_u16_u8_u8();
                self.exec_call_attr_kw(
                    StringId::from_index(name),
                    usize::from(pos),
                    usize::from(kw),
                    opcode == Opcode::CallPreparedAttr,
                )
                .map(Some)
            }
            _ => {
                return Err(RunError::internal(
                    "jit: a site for an instruction that cannot be stepped",
                ));
            }
        };
        Ok(match call? {
            Some(result) => self.stepped(result),
            None => Stepped::Done,
        })
    }
}
