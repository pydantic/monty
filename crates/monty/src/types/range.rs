//! Python range type implementation.
//!
//! Provides a range object that supports iteration over an arithmetic progression
//! of arbitrary-precision integers with configurable start, stop, and step values.

use std::{
    borrow::Cow,
    cmp::Ordering,
    collections::hash_map::DefaultHasher,
    fmt::Write,
    hash::{Hash, Hasher},
    mem::{size_of, take},
};

use monty_macros::pyattrs;
use monty_types::ResourceTracker;
use num_bigint::BigInt;
use num_integer::{Integer, div_ceil};
use num_traits::{FromPrimitive, One, Signed, ToPrimitive, Zero};

use crate::{
    args::ArgValues,
    bytecode::{CallResult, VM},
    defer_drop,
    exception_private::{ExcType, ExcTypeExt, RunResult},
    hash::HashValue,
    heap::{HeapId, HeapItem, HeapObjectRead},
    intern::StaticStrings,
    py_attrs::PyAttrs,
    resource_checks::{check_div_size, check_mult_size},
    types::{
        Complex, LazyHeapSet, LongInt, PyTrait, Slice, Type, TypeRef,
        long_int::{bigint_cmp_i64, bigint_eq_i64, bigint_repr_fmt, wide_i128_into_value},
        str::PyStr,
    },
    value::Value,
};

/// Arbitrary-precision range parameters when any bound or step exceeds `i64`.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub(crate) struct BigRange {
    pub start: BigInt,
    pub stop: BigInt,
    pub step: BigInt,
}

/// Python range object representing an immutable sequence of integers.
///
/// Supports three forms of construction:
/// - `range(stop)` - integers from `0` to `stop - 1`
/// - `range(start, stop)` - integers from `start` to `stop - 1`
/// - `range(start, stop, step)` - integers from `start`, incrementing by `step`
///
/// Ranges whose parameters fit in `i64` use the inline `Small` variant (byte-identical
/// in session dumps to the legacy 3-`i64` struct); larger parameters promote to `Big`.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(untagged)]
pub(crate) enum Range {
    /// Fast path for ranges whose start, stop, and step fit in `i64`.
    Small {
        /// The starting value (inclusive). Defaults to 0.
        start: i64,
        /// The ending value (exclusive).
        stop: i64,
        /// The step between values. Defaults to 1. Cannot be 0.
        step: i64,
    },
    /// Arbitrary-precision bounds when any parameter exceeds `i64`.
    Big(Box<BigRange>),
}

const _: () = assert!(size_of::<Range>() <= 32);

/// Extracted integer constructor argument before deciding between `Small` and `Big`.
enum RangeArg {
    Small(i64),
    Big(BigInt),
}

impl RangeArg {
    fn is_zero(&self) -> bool {
        match self {
            Self::Small(i) => *i == 0,
            Self::Big(bi) => bi.is_zero(),
        }
    }

    fn into_bigint(self) -> BigInt {
        match self {
            Self::Small(i) => BigInt::from(i),
            Self::Big(bi) => bi,
        }
    }
}

impl Range {
    /// Creates a new `Small` range with the given `i64` start, stop, and step.
    ///
    /// # Panics
    /// Panics in debug builds if step is 0.
    #[must_use]
    pub(crate) fn new(start: i64, stop: i64, step: i64) -> Self {
        debug_assert!(step != 0, "range step cannot be 0");
        Self::Small { start, stop, step }
    }

    /// Creates a canonical range from arbitrary-precision bounds, demoting to `Small`
    /// whenever all three parameters fit in `i64`.
    #[must_use]
    fn from_bigints(start: BigInt, stop: BigInt, step: BigInt) -> Self {
        debug_assert!(!step.is_zero(), "range step cannot be 0");
        if let (Some(start), Some(stop), Some(step)) = (start.to_i64(), stop.to_i64(), step.to_i64()) {
            Self::Small { start, stop, step }
        } else {
            Self::Big(Box::new(BigRange { start, stop, step }))
        }
    }

    /// Creates a canonical range from constructor arguments without allocating `BigInt`s on the small path.
    #[must_use]
    fn from_args(start: RangeArg, stop: RangeArg, step: RangeArg) -> Self {
        match (start, stop, step) {
            (RangeArg::Small(start), RangeArg::Small(stop), RangeArg::Small(step)) => Self::new(start, stop, step),
            (start, stop, step) => Self::from_bigints(start.into_bigint(), stop.into_bigint(), step.into_bigint()),
        }
    }

    /// Exact length of a `Small` range without overflowing `i64`.
    fn len_i128_small(start: i64, stop: i64, step: i64) -> i128 {
        let start = i128::from(start);
        let stop = i128::from(stop);
        let step = i128::from(step);
        div_ceil(stop - start, step).max(0)
    }

    /// Returns the exact arbitrary-precision length of the range.
    #[must_use]
    pub(crate) fn len_bigint(&self) -> BigInt {
        match self {
            Self::Small { start, stop, step } => BigInt::from(Self::len_i128_small(*start, *stop, *step)),
            Self::Big(big) => range_len_bigint(&big.start, &big.stop, &big.step),
        }
    }

    /// Returns the length if it fits in `i64` (`sys.maxsize`), or CPython's `OverflowError`.
    pub(crate) fn len_i64_checked(&self) -> RunResult<i64> {
        match self {
            Self::Small { start, stop, step } => {
                i64::try_from(Self::len_i128_small(*start, *stop, *step)).map_err(|_| ExcType::overflow_c_ssize_t())
            }
            Self::Big(big) => range_len_bigint(&big.start, &big.stop, &big.step)
                .to_i64()
                .ok_or_else(ExcType::overflow_c_ssize_t),
        }
    }

    /// Returns whether the range yields zero elements (O(1), no division).
    #[must_use]
    pub fn is_empty(&self) -> bool {
        match self {
            Self::Small { start, stop, step } => {
                if *step > 0 {
                    start >= stop
                } else {
                    start <= stop
                }
            }
            Self::Big(big) => {
                if big.step.is_positive() {
                    big.start >= big.stop
                } else {
                    big.start <= big.stop
                }
            }
        }
    }

    /// Checks if an `i64` value is contained within this range (O(1)).
    pub fn contains_i64(&self, n: i64, tracker: &ResourceTracker) -> RunResult<bool> {
        match self {
            Self::Small { start, stop, step } => Ok(contains_i64_small(*start, *stop, *step, n)),
            Self::Big(big) => {
                let in_bounds = if big.step.is_positive() {
                    bigint_cmp_i64(&big.start, n) != Ordering::Greater
                        && bigint_cmp_i64(&big.stop, n) == Ordering::Greater
                } else {
                    bigint_cmp_i64(&big.start, n) != Ordering::Less && bigint_cmp_i64(&big.stop, n) == Ordering::Less
                };
                if !in_bounds {
                    return Ok(false);
                }
                check_div_size(big.start.bits().max(64).saturating_add(1), tracker)?;
                Ok(((BigInt::from(n) - &big.start) % &big.step).is_zero())
            }
        }
    }

    /// Checks if an arbitrary-precision integer is contained within this range (O(1)).
    pub fn contains_bigint(&self, n: &BigInt, tracker: &ResourceTracker) -> RunResult<bool> {
        match self {
            Self::Small { start, stop, step } => {
                Ok(n.to_i64().is_some_and(|i| contains_i64_small(*start, *stop, *step, i)))
            }
            Self::Big(big) => {
                let in_bounds = if big.step.is_positive() {
                    n >= &big.start && n < &big.stop
                } else {
                    n <= &big.start && n > &big.stop
                };
                if !in_bounds {
                    return Ok(false);
                }
                check_div_size(n.bits().max(big.start.bits()).saturating_add(1), tracker)?;
                Ok(((n - &big.start) % &big.step).is_zero())
            }
        }
    }

    fn start_cow(&self) -> Cow<'_, BigInt> {
        match self {
            Self::Small { start, .. } => Cow::Owned(BigInt::from(*start)),
            Self::Big(big) => Cow::Borrowed(&big.start),
        }
    }

    fn step_cow(&self) -> Cow<'_, BigInt> {
        match self {
            Self::Small { step, .. } => Cow::Owned(BigInt::from(*step)),
            Self::Big(big) => Cow::Borrowed(&big.step),
        }
    }

    fn start_eq(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Small { start: a, .. }, Self::Small { start: b, .. }) => a == b,
            (Self::Small { start: a, .. }, Self::Big(b)) => bigint_eq_i64(&b.start, *a),
            (Self::Big(a), Self::Small { start: b, .. }) => bigint_eq_i64(&a.start, *b),
            (Self::Big(a), Self::Big(b)) => a.start == b.start,
        }
    }

    fn step_eq(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Small { step: a, .. }, Self::Small { step: b, .. }) => a == b,
            (Self::Small { step: a, .. }, Self::Big(b)) => bigint_eq_i64(&b.step, *a),
            (Self::Big(a), Self::Small { step: b, .. }) => bigint_eq_i64(&a.step, *b),
            (Self::Big(a), Self::Big(b)) => a.step == b.step,
        }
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
                let stop = extract_range_arg(first_arg, vm)?;
                Self::from_args(RangeArg::Small(0), stop, RangeArg::Small(1))
            }
            [first_arg, second_arg] => {
                let start = extract_range_arg(first_arg, vm)?;
                let stop = extract_range_arg(second_arg, vm)?;
                Self::from_args(start, stop, RangeArg::Small(1))
            }
            [first_arg, second_arg, third_arg] => {
                let start = extract_range_arg(first_arg, vm)?;
                let stop = extract_range_arg(second_arg, vm)?;
                let step = extract_range_arg(third_arg, vm)?;
                if step.is_zero() {
                    return Err(ExcType::value_error_range_step_zero());
                }
                Self::from_args(start, stop, step)
            }
            _ => return Err(ExcType::type_error_at_most("range", 3, pos_args.len())),
        };

        Ok(Value::allocate(range, vm.heap))
    }

    /// Handles slice-based indexing for ranges, returning a new `Range`.
    fn getitem_slice(&self, slice: &Slice, vm: &VM<'_>) -> RunResult<Value> {
        if let Self::Small {
            start: self_start,
            stop: self_stop,
            step: self_step,
        } = *self
            && matches!(slice, Slice::Small { .. })
            && let Ok(range_len) = i64::try_from(Self::len_i128_small(self_start, self_stop, self_step))
        {
            let (start, stop, step) = slice.indices_i64(range_len)?;
            let self_step_128 = i128::from(self_step);
            let self_start_128 = i128::from(self_start);
            let new_step = self_step_128.checked_mul(i128::from(step));
            let new_start = i128::from(start)
                .checked_mul(self_step_128)
                .and_then(|d| self_start_128.checked_add(d));
            let new_stop = i128::from(stop)
                .checked_mul(self_step_128)
                .and_then(|d| self_start_128.checked_add(d));
            if let (Some(ns), Some(ne), Some(nst)) = (new_start, new_stop, new_step)
                && let (Ok(ns), Ok(ne), Ok(nst)) = (i64::try_from(ns), i64::try_from(ne), i64::try_from(nst))
            {
                return Ok(Value::allocate(Self::new(ns, ne, nst), vm.heap));
            }
        }

        let len = self.len_bigint();
        let (start, stop, step) = slice.indices_bigint(&len)?;
        let self_start = self.start_cow();
        let self_step = self.step_cow();
        let tracker = vm.heap.tracker();

        check_mult_size(self_step.bits(), step.bits(), tracker)?;
        let new_step = self_step.as_ref() * &step;
        check_mult_size(start.bits(), self_step.bits(), tracker)?;
        let new_start = self_start.as_ref() + start * self_step.as_ref();
        // Like CPython, the stop is the slice's stop index mapped through the range,
        // not rounded up to the next multiple of the new step.
        check_mult_size(stop.bits(), self_step.bits(), tracker)?;
        let new_stop = self_start.as_ref() + stop * self_step.as_ref();

        Ok(Value::allocate(
            Self::from_bigints(new_start, new_stop, new_step),
            vm.heap,
        ))
    }
}

impl Default for Range {
    fn default() -> Self {
        Self::new(0, 0, 1)
    }
}

fn contains_i64_small(start: i64, stop: i64, step: i64, n: i64) -> bool {
    let in_bounds = if step > 0 {
        n >= start && n < stop
    } else {
        n <= start && n > stop
    };
    if !in_bounds {
        return false;
    }
    (i128::from(n) - i128::from(start)) % i128::from(step) == 0
}

fn range_len_bigint(start: &BigInt, stop: &BigInt, step: &BigInt) -> BigInt {
    if step.is_positive() {
        if start >= stop {
            BigInt::ZERO
        } else {
            (stop - start).div_ceil(step)
        }
    } else if start <= stop {
        BigInt::ZERO
    } else {
        (start - stop).div_ceil(&(-step))
    }
}

fn extract_range_arg(arg: &Value, vm: &mut VM<'_>) -> RunResult<RangeArg> {
    match arg {
        Value::Int(i) => Ok(RangeArg::Small(*i)),
        Value::Bool(b) => Ok(RangeArg::Small(i64::from(*b))),
        _ => {
            let index = arg.py_index_sync(vm)?;
            defer_drop!(index, vm);
            Ok(match index {
                Value::Int(i) => RangeArg::Small(*i),
                Value::Bool(b) => RangeArg::Small(i64::from(*b)),
                _ => {
                    let bi = index.as_long_int(vm).expect("py_index returned an integer");
                    bi.to_i64().map_or_else(|| RangeArg::Big(bi.clone()), RangeArg::Small)
                }
            })
        }
    }
}

fn hash_range_len(len: &BigInt, hasher: &mut DefaultHasher) {
    if let Some(small) = len.to_usize() {
        small.hash(hasher);
    } else {
        len.hash(hasher);
    }
}

fn hash_range_int(value: &BigInt, hasher: &mut DefaultHasher) {
    if let Some(small) = value.to_i64() {
        small.hash(hasher);
    } else {
        value.hash(hasher);
    }
}

impl<'h> PyTrait<'h> for HeapObjectRead<'h, Range> {
    fn py_is_iterable(&self, _vm: &VM<'h>) -> bool {
        true
    }

    /// O(1) containment: test the bounds and step alignment of an equal integer.
    fn py_contains_impl(&self, item: &Value, vm: &mut VM<'h>) -> RunResult<Option<bool>> {
        let range = self.get(vm.heap);
        let tracker = vm.heap.tracker();
        let real = match item {
            Value::Int(i) => return Ok(Some(range.contains_i64(*i, tracker)?)),
            Value::Bool(b) => return Ok(Some(range.contains_i64(i64::from(*b), tracker)?)),
            Value::Float(f) => *f,
            _ if let Some(bi) = item.as_long_int(vm) => return Ok(Some(range.contains_bigint(bi, tracker)?)),
            _ => match item.get_as::<Complex>(vm.heap) {
                Some(z) if z.imag == 0.0 => z.real,
                _ => return Ok(Some(false)),
            },
        };
        if !real.is_finite() || real.fract() != 0.0 {
            return Ok(Some(false));
        }
        match range {
            Range::Small { start, stop, step } => {
                // Exclusive upper bound: `i64::MAX as f64` rounds up to 2^63, which
                // a cast would saturate back down to `i64::MAX`.
                if real < i64::MIN as f64 || real >= i64::MAX as f64 {
                    return Ok(Some(false));
                }
                #[expect(clippy::cast_possible_truncation)]
                let n = real as i64;
                Ok(Some(contains_i64_small(*start, *stop, *step, n)))
            }
            Range::Big(_) => {
                let n = BigInt::from_f64(real).expect("finite integer f64 converts to BigInt");
                Ok(Some(range.contains_bigint(&n, tracker)?))
            }
        }
    }

    fn py_type(&self, _vm: &VM<'h>) -> TypeRef {
        Type::Range.into()
    }

    fn py_iter(&self, vm: &mut VM<'h>) -> RunResult<CallResult> {
        Ok(CallResult::Value(RangeIterator::allocate(self.get(vm.heap), vm)))
    }

    fn py_len_impl(&self, vm: &mut VM<'h>) -> RunResult<Option<CallResult>> {
        self.get(vm.heap)
            .len_i64_checked()
            .map(|length| Some(CallResult::Value(Value::Int(length))))
    }

    fn py_getitem(&self, key: &Value, vm: &mut VM<'h>) -> RunResult<Value> {
        if let Some(slice) = key.get_as::<Slice>(vm.heap) {
            return self.get(vm.heap).getitem_slice(slice, vm);
        }

        // Fast path for machine-sized index into a `Small` range.
        if let Value::Int(index) = *key
            && let Range::Small { start, stop, step } = *self.get(vm.heap)
        {
            let len = Range::len_i128_small(start, stop, step);
            let index = i128::from(index);
            let normalized = if index < 0 { index + len } else { index };
            if normalized < 0 || normalized >= len {
                return Err(ExcType::range_index_error());
            }
            let offset = i128::from(start) + normalized * i128::from(step);
            let offset_i64 = i64::try_from(offset).map_err(|_| ExcType::overflow_c_ssize_t())?;
            return Ok(Value::Int(offset_i64));
        }

        // Run `__index__` before reading the range, since user `__index__` re-enters the VM.
        let Some(index_val) = key.py_index_impl_sync(vm)? else {
            return Err(ExcType::type_error_indices(Type::Range, &key.py_type_name(vm)));
        };
        defer_drop!(index_val, vm);

        let index_bi: Cow<'_, BigInt> = match index_val {
            Value::Int(i) => Cow::Owned(BigInt::from(*i)),
            Value::Bool(b) => Cow::Owned(BigInt::from(i64::from(*b))),
            _ => Cow::Borrowed(index_val.as_long_int(vm).expect("py_index_impl validated an integer")),
        };

        let range = self.get(vm.heap);
        let len = range.len_bigint();
        let normalized = if index_bi.is_negative() {
            index_bi.as_ref() + &len
        } else {
            index_bi.into_owned()
        };
        if normalized.is_negative() || normalized >= len {
            return Err(ExcType::range_index_error());
        }

        let step = range.step_cow();
        check_mult_size(normalized.bits(), step.bits(), vm.heap.tracker())?;
        let offset = range.start_cow().as_ref() + normalized * step.as_ref();
        Ok(LongInt::new(offset).into_value(vm.heap))
    }

    fn py_eq_impl(&self, other: &Value, vm: &mut VM<'h>) -> RunResult<Option<bool>> {
        let Some(other) = other.read_as::<Range>(vm.heap) else {
            return Ok(None);
        };
        let a = self.get(vm.heap);
        let b = other.get(vm.heap);
        // Compare ranges by their actual sequences, not parameters.
        if let (
            Range::Small {
                start: a_start,
                stop: a_stop,
                step: a_step,
            },
            Range::Small {
                start: b_start,
                stop: b_stop,
                step: b_step,
            },
        ) = (a, b)
        {
            let len1 = Range::len_i128_small(*a_start, *a_stop, *a_step);
            let len2 = Range::len_i128_small(*b_start, *b_stop, *b_step);
            return Ok(Some(if len1 != len2 {
                false
            } else if len1 == 0 {
                true
            } else if len1 == 1 {
                a_start == b_start
            } else {
                a_start == b_start && a_step == b_step
            }));
        }

        let len1 = a.len_bigint();
        let len2 = b.len_bigint();
        Ok(Some(if len1 != len2 {
            false
        } else if len1.is_zero() {
            true
        } else if len1.is_one() {
            a.start_eq(b)
        } else {
            a.start_eq(b) && a.step_eq(b)
        }))
    }

    fn py_hash(&self, vm: &mut VM<'h>) -> RunResult<Option<HashValue>> {
        // Ranges are equal by the sequence they produce, so the hash depends only on
        // `(len, start [if len > 0], step [if len > 1])` using each component's
        // canonical value regardless of whether the range is stored as `Small` or `Big`.
        let mut hasher = DefaultHasher::new();
        match self.get(vm.heap) {
            Range::Small { start, stop, step } => {
                let len = Range::len_i128_small(*start, *stop, *step);
                if let Ok(len_usize) = usize::try_from(len) {
                    len_usize.hash(&mut hasher);
                } else {
                    BigInt::from(len).hash(&mut hasher);
                }
                if len > 0 {
                    start.hash(&mut hasher);
                    if len > 1 {
                        step.hash(&mut hasher);
                    }
                }
            }
            Range::Big(big) => {
                let len = range_len_bigint(&big.start, &big.stop, &big.step);
                hash_range_len(&len, &mut hasher);
                if !len.is_zero() {
                    hash_range_int(&big.start, &mut hasher);
                    if !len.is_one() {
                        hash_range_int(&big.step, &mut hasher);
                    }
                }
            }
        }
        Ok(Some(HashValue::new(hasher.finish())))
    }

    fn py_bool(&self, vm: &mut VM<'h>) -> RunResult<CallResult> {
        // A range can be truthy even when its length overflows.
        Ok(CallResult::Value(Value::Bool(!self.get(vm.heap).is_empty())))
    }

    fn py_repr_fmt(&self, f: &mut impl Write, vm: &mut VM<'h>, _heap_ids: &mut LazyHeapSet) -> RunResult<()> {
        match self.get(vm.heap) {
            Range::Small { start, stop, step } => {
                if *step == 1 {
                    Ok(write!(f, "range({start}, {stop})")?)
                } else {
                    Ok(write!(f, "range({start}, {stop}, {step})")?)
                }
            }
            Range::Big(big) => {
                f.write_str("range(")?;
                bigint_repr_fmt(&big.start, f)?;
                f.write_str(", ")?;
                bigint_repr_fmt(&big.stop, f)?;
                if !big.step.is_one() {
                    f.write_str(", ")?;
                    bigint_repr_fmt(&big.step, f)?;
                }
                Ok(f.write_char(')')?)
            }
        }
    }

    fn py_getattr(&self, attr: &PyStr<'h>, vm: &mut VM<'h>) -> RunResult<Option<CallResult>> {
        let value = match (attr.static_string(vm), self.get(vm.heap)) {
            (Some(StaticStrings::Start), Range::Small { start, .. }) => Value::Int(*start),
            (Some(StaticStrings::Stop), Range::Small { stop, .. }) => Value::Int(*stop),
            (Some(StaticStrings::Step), Range::Small { step, .. }) => Value::Int(*step),
            (Some(StaticStrings::Start), Range::Big(big)) => LongInt::new(big.start.clone()).into_value(vm.heap),
            (Some(StaticStrings::Stop), Range::Big(big)) => LongInt::new(big.stop.clone()).into_value(vm.heap),
            (Some(StaticStrings::Step), Range::Big(big)) => LongInt::new(big.step.clone()).into_value(vm.heap),
            _ => return Ok(None),
        };
        Ok(Some(CallResult::Value(value)))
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
    type Receiver = HeapObjectRead<'heap, Range>;

    /// Counts with O(1) int/bool/LongInt lookup and falls back to generic Python
    /// equality over the range for other probe types.
    #[pymethod(Count)]
    fn count<'h>(range: &HeapObjectRead<'h, Range>, args: ArgValues, vm: &mut VM<'h>) -> RunResult<Value> {
        let args = args.reject_kwargs("range.count", vm.heap)?;
        let value = args.get_one_arg("range.count", vm.heap)?;
        defer_drop!(value, vm);

        let tracker = vm.heap.tracker();
        match value {
            Value::Int(v) => return Ok(Value::Int(i64::from(range.get(vm.heap).contains_i64(*v, tracker)?))),
            Value::Bool(v) => {
                return Ok(Value::Int(i64::from(
                    range.get(vm.heap).contains_i64(i64::from(*v), tracker)?,
                )));
            }
            _ if let Some(bi) = value.as_long_int(vm) => {
                return Ok(Value::Int(i64::from(range.get(vm.heap).contains_bigint(bi, tracker)?)));
            }
            _ => {}
        }

        match range.get(vm.heap) {
            Range::Small { start, stop, step } => {
                let (start, step, len) = (*start, *step, Range::len_i128_small(*start, *stop, *step));
                let mut count = 0_i128;
                let mut steps = 0_usize;
                for index in 0..len {
                    vm.heap.tracker().check_time_every(steps)?;
                    steps = steps.wrapping_add(1);
                    let item = i128::from(start) + index * i128::from(step);
                    let item = Value::Int(i64::try_from(item).expect("small range element must fit in i64"));
                    if value.py_eq(&item, vm)? {
                        count += 1;
                    }
                }
                Ok(i64::try_from(count).map_or_else(|_| wide_i128_into_value(count, vm.heap), Value::Int))
            }
            Range::Big(big) => {
                let len = range_len_bigint(&big.start, &big.stop, &big.step);
                if len.is_zero() {
                    return Ok(Value::Int(0));
                }
                let mut current = big.start.clone();
                let step = big.step.clone();
                let mut count = BigInt::ZERO;
                let mut remaining = len;
                let mut steps = 0_usize;
                while !remaining.is_zero() {
                    vm.heap.tracker().check_time_every(steps)?;
                    steps = steps.wrapping_add(1);
                    let item = LongInt::new(current.clone()).into_value(vm.heap);
                    let eq = {
                        defer_drop!(item, vm);
                        value.py_eq(item, vm)?
                    };
                    if eq {
                        count += 1_u8;
                    }
                    remaining -= 1_u8;
                    if !remaining.is_zero() {
                        current += &step;
                    }
                }
                Ok(LongInt::new(count).into_value(vm.heap))
            }
        }
    }

    /// Finds ints/bools/LongInts in O(1) and uses generic Python equality as the
    /// fallback for all other values.
    #[pymethod(Index)]
    fn index<'h>(range: &HeapObjectRead<'h, Range>, args: ArgValues, vm: &mut VM<'h>) -> RunResult<Value> {
        let args = args.reject_kwargs("range.index", vm.heap)?;
        let value = args.get_one_arg("range.index", vm.heap)?;
        defer_drop!(value, vm);

        let small_int = match value {
            Value::Int(v) => Some(*v),
            Value::Bool(v) => Some(i64::from(*v)),
            _ => None,
        };
        if let Some(v) = small_int {
            return match range.get(vm.heap) {
                Range::Small { start, stop, step } => {
                    if contains_i64_small(*start, *stop, *step, v) {
                        let idx = (i128::from(v) - i128::from(*start)) / i128::from(*step);
                        Ok(i64::try_from(idx).map_or_else(|_| wide_i128_into_value(idx, vm.heap), Value::Int))
                    } else {
                        Err(ExcType::value_error_not_in_range())
                    }
                }
                Range::Big(big) => {
                    if range.get(vm.heap).contains_i64(v, vm.heap.tracker())? {
                        let idx = (BigInt::from(v) - &big.start) / &big.step;
                        Ok(LongInt::new(idx).into_value(vm.heap))
                    } else {
                        Err(ExcType::value_error_not_in_range())
                    }
                }
            };
        }
        if let Some(bi) = value.as_long_int(vm) {
            let r = range.get(vm.heap);
            if r.contains_bigint(bi, vm.heap.tracker())? {
                let idx = (bi - r.start_cow().as_ref()) / r.step_cow().as_ref();
                return Ok(LongInt::new(idx).into_value(vm.heap));
            }
            return Err(ExcType::value_error_not_in_range());
        }

        match range.get(vm.heap) {
            Range::Small { start, stop, step } => {
                let (start, step, len) = (*start, *step, Range::len_i128_small(*start, *stop, *step));
                let mut steps = 0_usize;
                for index in 0..len {
                    vm.heap.tracker().check_time_every(steps)?;
                    steps = steps.wrapping_add(1);
                    let item = i128::from(start) + index * i128::from(step);
                    let item = Value::Int(i64::try_from(item).expect("small range element must fit in i64"));
                    if value.py_eq(&item, vm)? {
                        return Ok(
                            i64::try_from(index).map_or_else(|_| wide_i128_into_value(index, vm.heap), Value::Int)
                        );
                    }
                }
                Err(ExcType::value_error_not_in_sequence())
            }
            Range::Big(big) => {
                let len = range_len_bigint(&big.start, &big.stop, &big.step);
                if len.is_zero() {
                    return Err(ExcType::value_error_not_in_sequence());
                }
                let mut current = big.start.clone();
                let step = big.step.clone();
                let mut index = BigInt::ZERO;
                let mut steps = 0_usize;
                while index < len {
                    vm.heap.tracker().check_time_every(steps)?;
                    steps = steps.wrapping_add(1);
                    let item = LongInt::new(current.clone()).into_value(vm.heap);
                    let eq = {
                        defer_drop!(item, vm);
                        value.py_eq(item, vm)?
                    };
                    if eq {
                        return Ok(LongInt::new(index).into_value(vm.heap));
                    }
                    index += 1_u8;
                    if index < len {
                        current += &step;
                    }
                }
                Err(ExcType::value_error_not_in_sequence())
            }
        }
    }
}

/// Arbitrary-precision iteration state for large ranges.
#[derive(Debug, serde::Serialize, serde::Deserialize)]
pub(crate) struct BigRangeIterator {
    next: BigInt,
    step: BigInt,
    remaining: BigInt,
}

/// Iterator over the arithmetic progression represented by a range.
#[derive(Debug, serde::Serialize, serde::Deserialize)]
#[serde(untagged)]
pub(crate) enum RangeIterator {
    /// Fast path when next, step, and remaining all fit in machine integers.
    Small { next: i64, step: i64, remaining: usize },
    /// Arbitrary-precision iteration state when any parameter exceeds `i64`/`usize`.
    Big(Box<BigRangeIterator>),
}

const _: () = assert!(size_of::<RangeIterator>() <= 32);

impl RangeIterator {
    /// Allocates independent forward iteration state copied from `range`.
    fn allocate(range: &Range, vm: &VM<'_>) -> Value {
        let iter = match range {
            Range::Small { start, stop, step } => {
                let len = Range::len_i128_small(*start, *stop, *step);
                if let Ok(remaining) = usize::try_from(len) {
                    Self::Small {
                        next: *start,
                        step: *step,
                        remaining,
                    }
                } else {
                    Self::Big(Box::new(BigRangeIterator {
                        next: BigInt::from(*start),
                        step: BigInt::from(*step),
                        remaining: BigInt::from(len),
                    }))
                }
            }
            Range::Big(big) => {
                let len = range_len_bigint(&big.start, &big.stop, &big.step);
                if len.is_zero() {
                    Self::Small {
                        next: 0,
                        step: 1,
                        remaining: 0,
                    }
                } else if let (Some(next), Some(step), Some(remaining)) =
                    (big.start.to_i64(), big.step.to_i64(), len.to_usize())
                {
                    // Only safe as `Small` if the final element also fits in `i64`;
                    // otherwise an intermediate `next += step` could overflow `i64`.
                    let last = i128::try_from(remaining - 1)
                        .ok()
                        .and_then(|n| n.checked_mul(i128::from(step)))
                        .and_then(|delta| i128::from(next).checked_add(delta));
                    if last.and_then(|l| i64::try_from(l).ok()).is_some() {
                        Self::Small { next, step, remaining }
                    } else {
                        Self::Big(Box::new(BigRangeIterator {
                            next: big.start.clone(),
                            step: big.step.clone(),
                            remaining: len,
                        }))
                    }
                } else {
                    Self::Big(Box::new(BigRangeIterator {
                        next: big.start.clone(),
                        step: big.step.clone(),
                        remaining: len,
                    }))
                }
            }
        };
        Value::allocate(iter, vm.heap)
    }

    /// Allocates independent reverse iteration state for `reversed(range)`.
    pub(crate) fn allocate_reversed(range: &Range, vm: &VM<'_>) -> RunResult<Value> {
        let iter = match range {
            Range::Small { start, stop, step } => {
                let len = Range::len_i128_small(*start, *stop, *step);
                if len == 0 {
                    Self::Small {
                        next: 0,
                        step: 1,
                        remaining: 0,
                    }
                } else {
                    let last = i128::from(*start) + (len - 1) * i128::from(*step);
                    let rev_step = -i128::from(*step);
                    if let (Ok(next), Ok(step), Ok(remaining)) =
                        (i64::try_from(last), i64::try_from(rev_step), usize::try_from(len))
                    {
                        Self::Small { next, step, remaining }
                    } else {
                        Self::Big(Box::new(BigRangeIterator {
                            next: BigInt::from(last),
                            step: BigInt::from(rev_step),
                            remaining: BigInt::from(len),
                        }))
                    }
                }
            }
            Range::Big(big) => {
                let len = range_len_bigint(&big.start, &big.stop, &big.step);
                if len.is_zero() {
                    Self::Small {
                        next: 0,
                        step: 1,
                        remaining: 0,
                    }
                } else {
                    let last_idx = &len - 1_u8;
                    check_mult_size(last_idx.bits(), big.step.bits(), vm.heap.tracker())?;
                    let last = &big.start + last_idx * &big.step;
                    let rev_step = -&big.step;
                    if let (Some(next), Some(step), Some(remaining)) =
                        (last.to_i64(), rev_step.to_i64(), len.to_usize())
                        && big.start.to_i64().is_some()
                    {
                        Self::Small { next, step, remaining }
                    } else {
                        Self::Big(Box::new(BigRangeIterator {
                            next: last,
                            step: rev_step,
                            remaining: len,
                        }))
                    }
                }
            }
        };
        Ok(Value::allocate(iter, vm.heap))
    }

    /// Returns the number of values not yet yielded, saturating at `usize::MAX`.
    pub(crate) fn size_hint(&self) -> usize {
        match self {
            Self::Small { remaining, .. } => *remaining,
            Self::Big(iter) => iter.remaining.to_usize().unwrap_or(usize::MAX),
        }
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
        match self.get_mut(vm.heap) {
            RangeIterator::Small { next, step, remaining } => {
                if *remaining == 0 {
                    Ok(None)
                } else {
                    let value = *next;
                    *remaining -= 1;
                    if *remaining > 0 {
                        *next += *step;
                    }
                    Ok(Some(CallResult::Value(Value::Int(value))))
                }
            }
            RangeIterator::Big(iter) => {
                if iter.remaining.is_zero() {
                    Ok(None)
                } else {
                    let value = if iter.remaining.is_one() {
                        iter.remaining = BigInt::ZERO;
                        take(&mut iter.next)
                    } else {
                        let current = iter.next.clone();
                        iter.remaining -= 1_u8;
                        iter.next += &iter.step;
                        current
                    };
                    Ok(Some(CallResult::Value(LongInt::new(value).into_value(vm.heap))))
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use monty_types::ResourceLimits;

    use super::*;
    use crate::exception_private::RunError;

    #[derive(serde::Serialize)]
    struct LegacyRange {
        start: i64,
        stop: i64,
        step: i64,
    }

    #[derive(serde::Serialize)]
    struct LegacyRangeIterator {
        next: i64,
        step: i64,
        remaining: usize,
    }

    #[test]
    fn small_range_cbor_matches_legacy_encoding() {
        let legacy_bytes = minicbor_serde::to_vec(&LegacyRange {
            start: -10,
            stop: 100,
            step: 3,
        })
        .unwrap();
        let decoded: Range = minicbor_serde::from_slice(&legacy_bytes).unwrap();
        assert_eq!(
            decoded,
            Range::Small {
                start: -10,
                stop: 100,
                step: 3
            }
        );
        let reencoded = minicbor_serde::to_vec(&decoded).unwrap();
        assert_eq!(reencoded, legacy_bytes);
    }

    #[test]
    fn big_range_cbor_round_trips() {
        let big = Range::from_bigints(BigInt::from(0), BigInt::from(1_i64) << 100, BigInt::from(2));
        let bytes = minicbor_serde::to_vec(&big).unwrap();
        let decoded: Range = minicbor_serde::from_slice(&bytes).unwrap();
        assert_eq!(decoded, big);
    }

    #[test]
    fn range_iterator_cbor_legacy_and_big_round_trip() {
        let legacy_bytes = minicbor_serde::to_vec(&LegacyRangeIterator {
            next: 5,
            step: 2,
            remaining: 10,
        })
        .unwrap();
        let decoded: RangeIterator = minicbor_serde::from_slice(&legacy_bytes).unwrap();
        assert!(matches!(
            decoded,
            RangeIterator::Small {
                next: 5,
                step: 2,
                remaining: 10
            }
        ));
        assert_eq!(minicbor_serde::to_vec(&decoded).unwrap(), legacy_bytes);

        let big_iter = RangeIterator::Big(Box::new(BigRangeIterator {
            next: BigInt::from(1_i64) << 80,
            step: BigInt::from(-3),
            remaining: BigInt::from(1_i64) << 70,
        }));
        let bytes = minicbor_serde::to_vec(&big_iter).unwrap();
        let decoded: RangeIterator = minicbor_serde::from_slice(&bytes).unwrap();
        assert!(matches!(decoded, RangeIterator::Big(_)));
    }

    #[test]
    fn big_range_contains_respects_memory_limit() {
        // Operand wider than LARGE_RESULT_THRESHOLD (100 KiB = 800_000 bits)
        // must trip a tight max_memory limit before running BigInt subtraction/remainder.
        let huge_stop = BigInt::from(1_i64) << 1_000_000;
        let huge_probe = BigInt::from(1_i64) << 999_999;
        let range = Range::from_bigints(BigInt::ZERO, huge_stop, BigInt::from(3));
        let tracker = ResourceTracker::new(ResourceLimits::default().max_memory(1024));
        let err = range.contains_bigint(&huge_probe, &tracker).unwrap_err();
        assert!(matches!(
            err,
            RunError::UncatchableExc(exc) if exc.exc.exc_type() == ExcType::MemoryError
        ));
    }
}
