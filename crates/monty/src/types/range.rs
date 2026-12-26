//! Python range type implementation.
//!
//! Provides a range object that supports iteration over a sequence of integers
//! with configurable start, stop, and step values.

use std::{
    collections::hash_map::DefaultHasher,
    fmt::Write,
    hash::{Hash, Hasher},
};

use monty_macros::pyattrs;
use num_integer::div_ceil;

use crate::{
    args::ArgValues,
    bytecode::{CallResult, VM},
    defer_drop,
    exception_private::{ExcType, ExcTypeExt, RunResult},
    hash::HashValue,
    heap::{Heap, HeapId, HeapItem, HeapObjectRead, HeapReader},
    identity::Identity,
    intern::StaticStrings,
    py_attrs::PyAttrs,
    types::{
        Complex, LazyHeapSet, PyTrait, Slice, Type, TypeRef, long_int::wide_i128_into_value,
        py_trait::PyObjectIdentity, str::PyStr,
    },
    value::Value,
};

/// Range parameters that fit alongside the tag in a 16-byte value slot.
/// Derived equality compares the parameters for identity. Python equality compares sequences.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
pub(crate) struct InlineRange {
    #[serde(rename = "A")]
    start: i32,
    #[serde(rename = "B")]
    stop: i32,
    #[serde(rename = "S")]
    step: i32,
}

impl InlineRange {
    fn new(range: Range) -> Option<Self> {
        Some(Self {
            start: range.start.try_into().ok()?,
            stop: range.stop.try_into().ok()?,
            step: range.step.try_into().ok()?,
        })
    }

    /// Pack three disjoint 32-bit fields for id(). Map the default step to zero
    /// so the identity of range(stop) fits in an immediate Python integer.
    pub(crate) fn identity_payload(self) -> u128 {
        (u128::from(self.step.cast_unsigned() ^ 1) << 64)
            | (u128::from(self.start.cast_unsigned()) << 32)
            | u128::from(self.stop.cast_unsigned())
    }

    /// Advance the loop's private stack copy. Saturating an overshoot at either i32
    /// extreme always reaches or passes the exclusive stop, including for i32::MIN steps.
    #[inline]
    pub(crate) fn next_for(&mut self) -> Option<i64> {
        let current = self.start;
        if (self.step > 0 && current < self.stop) || (self.step < 0 && current > self.stop) {
            self.start = current.saturating_add(self.step);
            Some(i64::from(current))
        } else {
            None
        }
    }

    /// Widen before performing sequence arithmetic, including slicing.
    fn widen(self) -> Range {
        Range::new(self.start.into(), self.stop.into(), self.step.into())
    }
}

/// Both representations share the same sequence operations and native methods.
pub(crate) enum PyRange<'h> {
    Inline(InlineRange),
    Heap(HeapObjectRead<'h, Range>),
}

impl<'h> PyRange<'h> {
    fn get(&self, heap: &HeapReader<'h>) -> Range {
        match self {
            Self::Inline(range) => range.widen(),
            Self::Heap(range) => *range.get(heap),
        }
    }
}

impl PyObjectIdentity for PyRange<'_> {
    fn py_identity(&self) -> Identity {
        match self {
            Self::Inline(range) => Identity::InlineRange(*range),
            Self::Heap(range) => range.py_identity(),
        }
    }
}

/// Python range object representing an immutable sequence of integers.
///
/// Supports three forms of construction:
/// - `range(stop)` - integers from 0 to stop-1
/// - `range(start, stop)` - integers from start to stop-1
/// - `range(start, stop, step)` - integers from start, incrementing by step
///
/// The range is computed lazily during iteration, not stored as a list.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
pub(crate) struct Range {
    /// The starting value (inclusive). Defaults to 0.
    pub start: i64,
    /// The ending value (exclusive).
    pub stop: i64,
    /// The step between values. Defaults to 1. Cannot be 0.
    pub step: i64,
}

impl Range {
    /// Creates a new range with the given start, stop, and step.
    ///
    /// # Panics
    /// Panics in debug builds if step is zero.
    #[must_use]
    pub(crate) fn new(start: i64, stop: i64, step: i64) -> Self {
        debug_assert!(step != 0, "range step cannot be 0");
        Self { start, stop, step }
    }

    /// Creates a range from just a stop value (start=0, step=1).
    #[must_use]
    fn from_stop(stop: i64) -> Self {
        Self {
            start: 0,
            stop,
            step: 1,
        }
    }

    /// Creates a range from start and stop (step=1).
    #[must_use]
    fn from_start_stop(start: i64, stop: i64) -> Self {
        Self { start, stop, step: 1 }
    }

    /// Returns the length of the range (number of elements it will yield).
    #[must_use]
    pub fn len(&self) -> usize {
        self.len_i128().try_into().unwrap_or(usize::MAX)
    }

    /// Exact length before `len()` saturates to the target pointer width.
    pub(crate) fn len_i128(&self) -> i128 {
        // self.stop - self.start could be up to i64::MAX - i64::MIN, which overflows i64,
        // so we use i128 for the calculation to avoid overflow.
        let start = i128::from(self.start);
        let stop = i128::from(self.stop);
        let step = i128::from(self.step);

        div_ceil(stop - start, step).max(0)
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Checks if an integer value is contained within this range (O(1)).
    ///
    /// A value is contained if it falls within the range bounds and is aligned
    /// with the step (i.e., `(n - start) % step == 0`).
    ///
    /// The subtraction is widened to `i128` because `n - self.start` would
    /// overflow `i64` for ranges spanning the full integer span (e.g.
    /// `range(i64::MIN, i64::MAX, k)` checked against any positive `n`).
    #[must_use]
    pub fn contains(&self, n: i64) -> bool {
        let in_bounds = if self.step > 0 {
            n >= self.start && n < self.stop
        } else {
            n <= self.start && n > self.stop
        };
        if !in_bounds {
            return false;
        }
        (i128::from(n) - i128::from(self.start)) % i128::from(self.step) == 0
    }

    /// Creates a range from the `range()` constructor call.
    ///
    /// Supports:
    /// - `range(stop)` - range from 0 to stop
    /// - `range(start, stop)` - range from start to stop
    /// - `range(start, stop, step)` - range with custom step
    pub fn init(vm: &mut VM<'_>, args: ArgValues) -> RunResult<Value> {
        let pos_args = args.into_pos_only("range", vm.heap)?;
        defer_drop!(pos_args, vm);

        let range = match pos_args.as_slice() {
            [] => return Err(ExcType::type_error_at_least("range", 1, 0)),
            [first_arg] => {
                let stop = first_arg.as_int(vm)?;
                Self::from_stop(stop)
            }
            [first_arg, second_arg] => {
                let start = first_arg.as_int(vm)?;
                let stop = second_arg.as_int(vm)?;
                Self::from_start_stop(start, stop)
            }
            [first_arg, second_arg, third_arg] => {
                let start = first_arg.as_int(vm)?;
                let stop = second_arg.as_int(vm)?;
                let step = third_arg.as_int(vm)?;
                if step == 0 {
                    return Err(ExcType::value_error_range_step_zero());
                }
                Self::new(start, stop, step)
            }
            _ => return Err(ExcType::type_error_at_most("range", 3, pos_args.len())),
        };

        Ok(range.into_value(vm.heap))
    }

    /// Constructors and slicing choose storage independently for each new range.
    fn into_value(self, heap: &Heap) -> Value {
        match InlineRange::new(self) {
            Some(range) => Value::InlineRange(range),
            None => Value::allocate(self, heap),
        }
    }

    /// Handles slice-based indexing for ranges.
    ///
    /// Returns a new range object representing the sliced view.
    /// The new range has computed start, stop, and step values.
    fn getitem_slice(&self, slice: &Slice) -> RunResult<Self> {
        let range_len = self.len();
        let (start, stop, step) = slice.indices(range_len)?;

        // All intermediate arithmetic is done in `i128` to avoid saturating during
        // calculation. If any of the resulting `start`, `stop`, or `step`
        // values do not fit in `i64`, we raise `OverflowError` — Monty's `Range`
        // stores `i64`, so unlike CPython we cannot represent a range whose
        // parameters exceed that span.
        let self_step = i128::from(self.step);
        let self_start = i128::from(self.start);
        let slice_step = i128::from(step);

        let new_step_i128 = self_step * slice_step;
        let new_start_i128 = self_start + i128::from(start) * self_step;
        // Like CPython, the stop is the slice's stop index mapped through the range,
        // not rounded up to the next multiple of the new step.
        let new_stop_i128 = self_start + i128::from(stop) * self_step;

        let new_step = i64::try_from(new_step_i128).map_err(|_| ExcType::overflow_c_ssize_t())?;
        let new_start = i64::try_from(new_start_i128).map_err(|_| ExcType::overflow_c_ssize_t())?;
        let new_stop = i64::try_from(new_stop_i128).map_err(|_| ExcType::overflow_c_ssize_t())?;

        Ok(Self::new(new_start, new_stop, new_step))
    }
}

impl Default for Range {
    fn default() -> Self {
        Self::from_stop(0)
    }
}

impl<'h> PyTrait<'h> for PyRange<'h> {
    fn py_is_iterable(&self, _vm: &VM<'h>) -> bool {
        true
    }

    /// O(1) containment: test the bounds and step alignment of an equal integer.
    fn py_contains_impl(&self, item: &Value, vm: &mut VM<'h>) -> RunResult<Option<bool>> {
        let range = self.get(vm.heap);
        let real = match item {
            Value::Int(i) => return Ok(Some(range.contains(*i))),
            Value::Bool(b) => return Ok(Some(range.contains(i64::from(*b)))),
            Value::Float(f) => *f,
            _ => match item.get_as::<Complex>(vm.heap) {
                Some(z) if z.imag == 0.0 => z.real,
                _ => return Ok(Some(false)),
            },
        };
        // Exclusive upper bound: `i64::MAX as f64` rounds up to 2^63, which
        // a cast would saturate back down to `i64::MAX`.
        if real.fract() != 0.0 || real < i64::MIN as f64 || real >= i64::MAX as f64 {
            return Ok(Some(false));
        }
        #[expect(clippy::cast_possible_truncation)]
        let n = real as i64;
        Ok(Some(range.contains(n)))
    }

    fn py_type(&self, _vm: &VM<'h>) -> TypeRef {
        Type::Range.into()
    }

    fn py_iter(&self, vm: &mut VM<'h>) -> RunResult<CallResult> {
        Ok(CallResult::Value(RangeIterator::allocate(self.get(vm.heap), vm)))
    }

    fn py_len_impl(&self, vm: &mut VM<'h>) -> RunResult<Option<CallResult>> {
        i64::try_from(self.get(vm.heap).len_i128())
            .map(|length| Some(CallResult::Value(Value::Int(length))))
            .map_err(|_| ExcType::overflow_c_ssize_t())
    }

    fn py_getitem(&self, key: &Value, vm: &mut VM<'h>) -> RunResult<Value> {
        let range = self.get(vm.heap);
        if let Some(slice) = key.get_as::<Slice>(vm.heap) {
            return Ok(range.getitem_slice(slice)?.into_value(vm.heap));
        }

        // Calculate in i128 space to avoid overflow issues with large ranges and indices.

        // Extract integer index, accepting Int, Bool (True=1, False=0), and LongInt
        let index = i128::from(key.as_index(vm, Type::Range)?);

        // Get range length for normalization
        let len = range.len_i128();

        let normalized = if index < 0 { index + len } else { index };

        // Bounds check
        if normalized < 0 || normalized >= len {
            return Err(ExcType::range_index_error());
        }

        // Calculate: start + normalized * step.
        //
        // Mathematically `offset` falls within `[min(start, stop), max(start, stop))`
        // — within i64 — when the `Range` invariant holds (every element is a valid
        // i64). The fallible conversion below is defence-in-depth so that an invariant
        // violation surfaces as a Python `OverflowError` rather than a host panic.
        let offset = i128::from(range.start) + (normalized * i128::from(range.step));
        let offset_i64 = i64::try_from(offset).map_err(|_| ExcType::overflow_c_ssize_t())?;
        Ok(Value::Int(offset_i64))
    }

    fn py_eq_impl(&self, other: &Value, vm: &mut VM<'h>) -> RunResult<Option<bool>> {
        let a = self.get(vm.heap);
        let b = match other {
            Value::InlineRange(range) => range.widen(),
            _ => match other.get_as::<Range>(vm.heap) {
                Some(range) => *range,
                None => return Ok(None),
            },
        };
        // Compare ranges by their actual sequences, not parameters.
        // Two ranges are equal if they produce the same elements.
        let len1 = a.len();
        let len2 = b.len();
        Ok(Some(if len1 != len2 {
            false
        } else if len1 == 0 {
            true // Both empty
        } else if len1 == 1 {
            // Single-element ranges are equal when their one element matches,
            // regardless of step (e.g. range(0, 1, 1) == range(0, 2, 2)).
            a.start == b.start
        } else {
            // Same length (>1) - compare first element and step.
            a.start == b.start && a.step == b.step
        }))
    }

    fn py_hash(&self, vm: &mut VM<'h>) -> RunResult<Option<HashValue>> {
        // Ranges are equal by the sequence they produce, so the hash must depend
        // only on what equality compares: length, then start (if non-empty), then
        // step (only if length > 1). Hashing the raw `start`/`stop`/`step` fields
        // would break `hash(a) == hash(b)` for equal ranges like `range(0, 1, 1)`
        // and `range(0, 2, 2)`.
        let r = self.get(vm.heap);
        let len = r.len();
        let mut hasher = DefaultHasher::new();
        len.hash(&mut hasher);
        if len > 0 {
            r.start.hash(&mut hasher);
            if len > 1 {
                r.step.hash(&mut hasher);
            }
        }
        Ok(Some(HashValue::new(hasher.finish())))
    }

    fn py_bool(&self, vm: &mut VM<'h>) -> RunResult<CallResult> {
        // A range can be truthy even when its length overflows.
        Ok(CallResult::Value(Value::Bool(!self.get(vm.heap).is_empty())))
    }

    fn py_repr_fmt(&self, f: &mut impl Write, vm: &mut VM<'h>, _heap_ids: &mut LazyHeapSet) -> RunResult<()> {
        let this = self.get(vm.heap);
        if this.step == 1 {
            Ok(write!(f, "range({}, {})", this.start, this.stop)?)
        } else {
            Ok(write!(f, "range({}, {}, {})", this.start, this.stop, this.step)?)
        }
    }

    fn py_getattr(&self, attr: &PyStr<'h>, vm: &mut VM<'h>) -> RunResult<Option<CallResult>> {
        let range = self.get(vm.heap);
        match attr.static_string(vm) {
            Some(StaticStrings::Start) => Ok(Some(CallResult::Value(Value::Int(range.start)))),
            Some(StaticStrings::Stop) => Ok(Some(CallResult::Value(Value::Int(range.stop)))),
            Some(StaticStrings::Step) => Ok(Some(CallResult::Value(Value::Int(range.step)))),
            _ => Ok(None),
        }
    }

    fn py_set_attr(&mut self, name: &PyStr<'h>, value: Value, vm: &mut VM<'h>) -> RunResult<()> {
        value.drop_with(vm);
        Err(match name.static_string(vm) {
            Some(StaticStrings::Start | StaticStrings::Stop | StaticStrings::Step) => {
                ExcType::attribute_error_readonly()
            }
            _ => ExcType::attribute_error_no_setattr(&self.py_type_name(vm), name.as_str(vm)),
        })
    }
}

impl HeapItem for Range {
    fn py_dec_ref_ids(&mut self, _stack: &mut Vec<HeapId>) {
        // Range doesn't contain heap references, nothing to do
    }
}

pub(crate) struct PyRangeImpl;

#[pyattrs(pytrait_adapters(__iter__))]
impl<'heap> PyAttrs<'heap> for PyRangeImpl {
    type Receiver = PyRange<'heap>;

    /// Counts with O(1) int/bool lookup, rejects out-of-span big ints early,
    /// and otherwise falls back to generic Python equality over the range.
    #[pymethod(Count)]
    fn count<'h>(range: &PyRange<'h>, args: ArgValues, vm: &mut VM<'h>) -> RunResult<Value> {
        let args = args.reject_kwargs("range.count", vm.heap)?;
        let value = args.get_one_arg("range.count", vm.heap)?;
        defer_drop!(value, vm);

        let range = range.get(vm.heap);
        match value {
            Value::Int(value) => Ok(Value::Int(i64::from(range.contains(*value)))),
            Value::Bool(value) => Ok(Value::Int(i64::from(range.contains(i64::from(*value))))),
            _ if value.as_long_int(vm).is_some() => Ok(Value::Int(0)),
            _ => {
                let mut count = 0_i128;
                for index in 0..range.len_i128() {
                    let check_index = usize::try_from(index).unwrap_or(usize::MAX);
                    vm.heap.tracker().check_time_every(check_index)?;
                    let item = i128::from(range.start) + index * i128::from(range.step);
                    let item = Value::Int(i64::try_from(item).expect("range element must fit in i64"));
                    if value.py_eq(&item, vm)? {
                        count += 1;
                    }
                }
                Ok(i64::try_from(count).map_or_else(|_| wide_i128_into_value(count, vm.heap), Value::Int))
            }
        }
    }

    /// Finds ints/bools in O(1), rejects out-of-span big ints early, and uses
    /// generic Python equality as the fallback for all other values.
    #[pymethod(Index)]
    fn index<'h>(range: &PyRange<'h>, args: ArgValues, vm: &mut VM<'h>) -> RunResult<Value> {
        let args = args.reject_kwargs("range.index", vm.heap)?;
        let value = args.get_one_arg("range.index", vm.heap)?;
        defer_drop!(value, vm);

        let range = range.get(vm.heap);
        let int_value = match value {
            Value::Int(value) => Some(*value),
            Value::Bool(value) => Some(i64::from(*value)),
            _ => None,
        };
        match int_value {
            Some(value) if range.contains(value) => {
                let index = (i128::from(value) - i128::from(range.start)) / i128::from(range.step);
                Ok(i64::try_from(index).map_or_else(|_| wide_i128_into_value(index, vm.heap), Value::Int))
            }
            Some(_) => Err(ExcType::value_error_not_in_range()),
            None if value.as_long_int(vm).is_some() => Err(ExcType::value_error_not_in_range()),
            None => {
                let mut index = 0_i128;
                let found = loop {
                    if index == range.len_i128() {
                        break None;
                    }
                    let check_index = usize::try_from(index).unwrap_or(usize::MAX);
                    vm.heap.tracker().check_time_every(check_index)?;
                    let item = i128::from(range.start) + index * i128::from(range.step);
                    let item = Value::Int(i64::try_from(item).expect("range element must fit in i64"));
                    if value.py_eq(&item, vm)? {
                        break Some(index);
                    }
                    index += 1;
                };
                match found {
                    Some(index) => {
                        Ok(i64::try_from(index).map_or_else(|_| wide_i128_into_value(index, vm.heap), Value::Int))
                    }
                    None => Err(ExcType::value_error_not_in_sequence()),
                }
            }
        }
    }
}

/// Iterator over the arithmetic progression represented by a range.
#[derive(Debug, serde::Serialize, serde::Deserialize)]
pub(crate) struct RangeIterator {
    next: i64,
    step: i64,
    remaining: usize,
}

impl RangeIterator {
    /// Allocates independent iteration state copied from `range`.
    fn allocate(range: Range, vm: &mut VM<'_>) -> Value {
        Value::allocate(
            Self {
                next: range.start,
                step: range.step,
                remaining: range.len(),
            },
            vm.heap,
        )
    }

    /// Returns the exact number of values not yet yielded.
    pub(crate) fn size_hint(&self) -> usize {
        self.remaining
    }
}

impl HeapItem for RangeIterator {
    fn py_dec_ref_ids(&mut self, _: &mut Vec<HeapId>) {}
}

impl<'h> PyTrait<'h> for HeapObjectRead<'h, RangeIterator> {
    fn py_length_hint(&self, vm: &VM<'h>) -> usize {
        self.get(vm.heap).size_hint()
    }

    fn py_is_iterable(&self, _: &VM<'h>) -> bool {
        true
    }

    fn py_type(&self, _: &VM<'h>) -> TypeRef {
        Type::RangeIterator.into()
    }

    fn py_iter(&self, vm: &mut VM<'h>) -> RunResult<CallResult> {
        Ok(CallResult::Value(self.clone_value(vm.heap)))
    }

    fn py_next(&mut self, vm: &mut VM<'h>) -> RunResult<Option<CallResult>> {
        let iter = self.get_mut(vm.heap);
        if iter.remaining == 0 {
            Ok(None)
        } else {
            let value = iter.next;
            iter.remaining -= 1;
            if iter.remaining > 0 {
                iter.next += iter.step;
            }
            Ok(Some(CallResult::Value(Value::Int(value))))
        }
    }
}

#[cfg(test)]
#[path = "../../tests/unit/range.rs"]
mod tests;
