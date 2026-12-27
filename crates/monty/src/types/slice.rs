//! Python slice type implementation.
//!
//! Provides a slice object representing start:stop:step indices for sequence slicing.
//! Each field is optional (None in Python), where None means "use the default for that field".

use std::{
    borrow::Cow,
    collections::hash_map::DefaultHasher,
    fmt::Write,
    hash::{Hash, Hasher},
    mem::size_of,
};

use monty_macros::pyattrs;
use num_bigint::BigInt;
use num_traits::{One, Signed, ToPrimitive, Zero};
use serde::{Serialize, Serializer, ser::SerializeStruct};

use super::LazyHeapSet;
use crate::{
    args::{ArgValues, FromArgs},
    bytecode::{CallResult, VM},
    defer_drop,
    exception_private::{ExcType, ExcTypeExt, RunResult},
    hash::HashValue,
    heap::{DropGuard, Heap, HeapId, HeapItem, HeapObjectRead},
    intern::StaticStrings,
    py_attrs::PyAttrs,
    string_builder::StringBuilder,
    types::{
        LongInt, PyTrait, Tuple, Type, TypeRef,
        long_int::{bigint_repr_fmt, check_bigint_str_digits_limit},
        str::PyStr,
    },
    value::Value,
};

const START_PRESENT: u8 = 1 << 0;
const STOP_PRESENT: u8 = 1 << 1;
const STEP_PRESENT: u8 = 1 << 2;

/// A single coerced slice bound before canonicalizing into `Slice::Small` or `Slice::Big`.
pub(crate) enum SliceBound {
    Small(i64),
    Big(BigInt),
}

impl SliceBound {
    fn into_bigint(self) -> BigInt {
        match self {
            Self::Small(i) => BigInt::from(i),
            Self::Big(bi) => bi,
        }
    }
}

/// Arbitrary-precision slice bounds when at least one bound exceeds `i64`.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub(crate) struct BigSlice {
    pub start: Option<BigInt>,
    pub stop: Option<BigInt>,
    pub step: Option<BigInt>,
}

/// Legacy/wire shape for [`Slice`] deserialization.
///
/// Small slices dump as `{start: Option<i64>, stop: Option<i64>, step: Option<i64>}`
/// for byte-identical compatibility with existing session dumps.
#[derive(serde::Deserialize)]
#[serde(untagged)]
enum DumpedSlice {
    Small {
        start: Option<i64>,
        stop: Option<i64>,
        step: Option<i64>,
    },
    Big(Box<BigSlice>),
}

/// Python slice object representing `start:stop:step` indices.
///
/// Each field is optional (`None` in Python means "use the default for that field
/// based on context"). Bounds that fit in `i64` stay inline in `Small` using a
/// 3-bit presence mask so `Slice` fits in 32 bytes on both 32-bit and 64-bit
/// targets; any bound outside `i64` promotes to `Big`.
///
/// When indexing a sequence of length `n`:
/// - `start` defaults to `0` (or `n - 1` if `step < 0`)
/// - `stop` defaults to `n` (or `-1` sentinel meaning "before index 0" if `step < 0`)
/// - `step` defaults to `1`
#[derive(Debug, Clone, PartialEq, Eq, serde::Deserialize)]
#[serde(from = "DumpedSlice")]
pub(crate) enum Slice {
    /// Fast path when every present bound fits in `i64`.
    /// Absent fields store `0` so derived `PartialEq` stays canonical.
    Small {
        start: i64,
        stop: i64,
        step: i64,
        present: u8,
    },
    /// Arbitrary-precision bounds when at least one bound exceeds `i64`.
    Big(Box<BigSlice>),
}

const _: () = assert!(size_of::<Slice>() <= 32);

impl From<DumpedSlice> for Slice {
    fn from(dumped: DumpedSlice) -> Self {
        match dumped {
            DumpedSlice::Small { start, stop, step } => Self::new(start, stop, step),
            DumpedSlice::Big(big) => Self::from_big_options(big.start, big.stop, big.step),
        }
    }
}

impl Serialize for Slice {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self {
            Self::Small {
                start,
                stop,
                step,
                present,
            } => {
                let mut state = serializer.serialize_struct("Slice", 3)?;
                state.serialize_field("start", &((*present & START_PRESENT) != 0).then_some(*start))?;
                state.serialize_field("stop", &((*present & STOP_PRESENT) != 0).then_some(*stop))?;
                state.serialize_field("step", &((*present & STEP_PRESENT) != 0).then_some(*step))?;
                state.end()
            }
            Self::Big(big) => big.serialize(serializer),
        }
    }
}

impl Hash for Slice {
    fn hash<H: Hasher>(&self, state: &mut H) {
        match self {
            Self::Small {
                start,
                stop,
                step,
                present,
            } => {
                ((*present & START_PRESENT) != 0).then_some(*start).hash(state);
                ((*present & STOP_PRESENT) != 0).then_some(*stop).hash(state);
                ((*present & STEP_PRESENT) != 0).then_some(*step).hash(state);
            }
            Self::Big(big) => {
                hash_opt_bigint(big.start.as_ref(), state);
                hash_opt_bigint(big.stop.as_ref(), state);
                hash_opt_bigint(big.step.as_ref(), state);
            }
        }
    }
}

fn hash_opt_bigint<H: Hasher>(value: Option<&BigInt>, state: &mut H) {
    match value {
        None => None::<i64>.hash(state),
        Some(bi) => {
            if let Some(small) = bi.to_i64() {
                Some(small).hash(state);
            } else {
                Some(bi).hash(state);
            }
        }
    }
}

impl Slice {
    /// Creates a new slice from `Option<i64>` bounds.
    #[must_use]
    pub fn new(start: Option<i64>, stop: Option<i64>, step: Option<i64>) -> Self {
        let mut present = 0;
        if start.is_some() {
            present |= START_PRESENT;
        }
        if stop.is_some() {
            present |= STOP_PRESENT;
        }
        if step.is_some() {
            present |= STEP_PRESENT;
        }
        Self::Small {
            start: start.unwrap_or(0),
            stop: stop.unwrap_or(0),
            step: step.unwrap_or(0),
            present,
        }
    }

    /// Creates a canonical slice from arbitrary-precision bounds.
    #[must_use]
    pub(crate) fn from_bounds(start: Option<SliceBound>, stop: Option<SliceBound>, step: Option<SliceBound>) -> Self {
        match (&start, &stop, &step) {
            (
                None | Some(SliceBound::Small(_)),
                None | Some(SliceBound::Small(_)),
                None | Some(SliceBound::Small(_)),
            ) => Self::new(
                start.map(|b| match b {
                    SliceBound::Small(i) => i,
                    SliceBound::Big(_) => unreachable!(),
                }),
                stop.map(|b| match b {
                    SliceBound::Small(i) => i,
                    SliceBound::Big(_) => unreachable!(),
                }),
                step.map(|b| match b {
                    SliceBound::Small(i) => i,
                    SliceBound::Big(_) => unreachable!(),
                }),
            ),
            _ => Self::from_big_options(
                start.map(SliceBound::into_bigint),
                stop.map(SliceBound::into_bigint),
                step.map(SliceBound::into_bigint),
            ),
        }
    }

    /// Canonicalizes optional `BigInt` bounds to `Small` whenever every present bound fits in `i64`.
    #[must_use]
    fn from_big_options(start: Option<BigInt>, stop: Option<BigInt>, step: Option<BigInt>) -> Self {
        let start_small = match &start {
            None => Some(None),
            Some(bi) => bi.to_i64().map(Some),
        };
        let stop_small = match &stop {
            None => Some(None),
            Some(bi) => bi.to_i64().map(Some),
        };
        let step_small = match &step {
            None => Some(None),
            Some(bi) => bi.to_i64().map(Some),
        };
        if let (Some(start), Some(stop), Some(step)) = (start_small, stop_small, step_small) {
            Self::new(start, stop, step)
        } else {
            Self::Big(Box::new(BigSlice { start, stop, step }))
        }
    }

    /// Returns whether the step is omitted (`None`) or equal to `1`.
    #[must_use]
    pub(crate) fn is_unit_step(&self) -> bool {
        match self {
            Self::Small { step, present, .. } => (*present & STEP_PRESENT) == 0 || *step == 1,
            Self::Big(big) => big.step.as_ref().is_none_or(One::is_one),
        }
    }

    /// Returns whether the step is explicitly `0`.
    #[must_use]
    pub(crate) fn is_step_zero(&self) -> bool {
        match self {
            Self::Small { step, present, .. } => (*present & STEP_PRESENT) != 0 && *step == 0,
            Self::Big(big) => big.step.as_ref().is_some_and(Zero::is_zero),
        }
    }

    /// Returns `(start, stop, step)` if all present bounds fit in `i64`.
    pub(crate) fn as_small(&self) -> Option<(Option<i64>, Option<i64>, Option<i64>)> {
        match self {
            Self::Small {
                start,
                stop,
                step,
                present,
            } => Some((
                ((*present & START_PRESENT) != 0).then_some(*start),
                ((*present & STOP_PRESENT) != 0).then_some(*stop),
                ((*present & STEP_PRESENT) != 0).then_some(*step),
            )),
            Self::Big(_) => None,
        }
    }

    /// Creates a slice from the `slice()` constructor call.
    ///
    /// Supports:
    /// - `slice(stop)` - slice with only stop (start=None, step=None)
    /// - `slice(start, stop)` - slice with start and stop (step=None)
    /// - `slice(start, stop, step)` - slice with all three components
    ///
    /// Each argument can be None to indicate "use default".
    pub fn init(vm: &mut VM<'_>, args: ArgValues) -> RunResult<Value> {
        let pos_args = args.into_pos_only("slice", vm.heap)?;
        defer_drop!(pos_args, vm);

        let slice = match pos_args.as_slice() {
            [] => return Err(ExcType::type_error_at_least("slice", 1, 0)),
            [first_arg] => {
                let stop = value_to_slice_bound(first_arg, vm)?;
                Self::from_bounds(None, stop, None)
            }
            [first_arg, second_arg] => {
                let start = value_to_slice_bound(first_arg, vm)?;
                let stop = value_to_slice_bound(second_arg, vm)?;
                Self::from_bounds(start, stop, None)
            }
            [first_arg, second_arg, third_arg] => {
                let start = value_to_slice_bound(first_arg, vm)?;
                let stop = value_to_slice_bound(second_arg, vm)?;
                let step = value_to_slice_bound(third_arg, vm)?;
                Self::from_bounds(start, stop, step)
            }
            _ => return Err(ExcType::type_error_at_most("slice", 3, pos_args.len())),
        };

        Ok(Value::allocate(slice, vm.heap))
    }

    /// Computes concrete indices for an in-memory sequence of the given `usize` length.
    ///
    /// Any bound outside `i64` saturates to `i64::MIN`/`i64::MAX`, which is exact
    /// because in-memory sequence lengths cannot exceed `isize::MAX <= i64::MAX`.
    pub fn indices(&self, length: usize) -> RunResult<(i64, i64, i64)> {
        let (start, stop, step) = match self {
            Self::Small {
                start,
                stop,
                step,
                present,
            } => (
                ((*present & START_PRESENT) != 0).then_some(*start),
                ((*present & STOP_PRESENT) != 0).then_some(*stop),
                ((*present & STEP_PRESENT) != 0).then_some(*step),
            ),
            Self::Big(big) => (
                big.start.as_ref().map(saturate_bigint_to_i64),
                big.stop.as_ref().map(saturate_bigint_to_i64),
                big.step.as_ref().map(saturate_bigint_to_i64),
            ),
        };
        let len = i64::try_from(length).unwrap_or(i64::MAX);
        indices_i64_parts(start, stop, step, len)
    }

    /// Computes concrete `i64` indices for a small slice against a non-negative `i64` length.
    pub(crate) fn indices_i64(&self, len: i64) -> RunResult<(i64, i64, i64)> {
        let (start, stop, step) = self.as_small().expect("indices_i64 requires Small slice");
        indices_i64_parts(start, stop, step, len)
    }

    /// Computes exact arbitrary-precision `(start, stop, step)` indices for `length >= 0`.
    pub(crate) fn indices_bigint(&self, length: &BigInt) -> RunResult<(BigInt, BigInt, BigInt)> {
        debug_assert!(!length.is_negative());
        let step = match self {
            Self::Small { step, present, .. } => {
                if (*present & STEP_PRESENT) != 0 {
                    BigInt::from(*step)
                } else {
                    BigInt::from(1)
                }
            }
            Self::Big(big) => big.step.clone().unwrap_or_else(|| BigInt::from(1)),
        };
        if step.is_zero() {
            return Err(ExcType::value_error_slice_step_zero());
        }

        let zero = BigInt::ZERO;
        let neg_one = BigInt::from(-1);
        let len_minus_1 = length - 1_u8;
        let (default_start, default_stop, lower, upper) = if step.is_positive() {
            (&zero, length, &zero, length)
        } else {
            (&len_minus_1, &neg_one, &neg_one, &len_minus_1)
        };

        let start = normalize_bigint_index(self.start_cow(), length, default_start, lower, upper);
        let stop = normalize_bigint_index(self.stop_cow(), length, default_stop, lower, upper);
        Ok((start, stop, step))
    }

    /// Formats this slice as `start:stop` or `start:stop:step` for `ForwardRef` subscripts.
    pub(crate) fn write_subscript(&self, text: &mut StringBuilder<'_>) -> RunResult<()> {
        match self {
            Self::Small {
                start,
                stop,
                step,
                present,
            } => {
                if (*present & START_PRESENT) != 0 {
                    text.push_fmt(format_args!("{start}"))?;
                }
                text.push(':')?;
                if (*present & STOP_PRESENT) != 0 {
                    text.push_fmt(format_args!("{stop}"))?;
                }
                if (*present & STEP_PRESENT) != 0 {
                    text.push_fmt(format_args!(":{step}"))?;
                }
            }
            Self::Big(big) => {
                if let Some(start) = &big.start {
                    check_bigint_str_digits_limit(start)?;
                    text.push_fmt(format_args!("{start}"))?;
                }
                text.push(':')?;
                if let Some(stop) = &big.stop {
                    check_bigint_str_digits_limit(stop)?;
                    text.push_fmt(format_args!("{stop}"))?;
                }
                if let Some(step) = &big.step {
                    check_bigint_str_digits_limit(step)?;
                    text.push_fmt(format_args!(":{step}"))?;
                }
            }
        }
        Ok(())
    }

    fn start_cow(&self) -> Option<Cow<'_, BigInt>> {
        match self {
            Self::Small { start, present, .. } => {
                ((*present & START_PRESENT) != 0).then(|| Cow::Owned(BigInt::from(*start)))
            }
            Self::Big(big) => big.start.as_ref().map(Cow::Borrowed),
        }
    }

    fn stop_cow(&self) -> Option<Cow<'_, BigInt>> {
        match self {
            Self::Small { stop, present, .. } => {
                ((*present & STOP_PRESENT) != 0).then(|| Cow::Owned(BigInt::from(*stop)))
            }
            Self::Big(big) => big.stop.as_ref().map(Cow::Borrowed),
        }
    }
}

fn indices_i64_parts(start: Option<i64>, stop: Option<i64>, step: Option<i64>, len: i64) -> RunResult<(i64, i64, i64)> {
    debug_assert!(len >= 0);
    let step = step.unwrap_or(1);
    if step == 0 {
        return Err(ExcType::value_error_slice_step_zero());
    }

    if step > 0 {
        let start = start.map_or(0, |s| normalize_index(s, len, 0, len));
        let stop = stop.map_or(len, |s| normalize_index(s, len, 0, len));
        Ok((start, stop, step))
    } else {
        let start = start.map_or(len - 1, |s| normalize_index(s, len, -1, len - 1));
        let stop = stop.map_or(-1, |s| normalize_index(s, len, -1, len - 1));
        Ok((start, stop, step))
    }
}

fn saturate_bigint_to_i64(value: &BigInt) -> i64 {
    value
        .to_i64()
        .unwrap_or_else(|| if value.is_negative() { i64::MIN } else { i64::MAX })
}

fn normalize_bigint_index(
    index: Option<Cow<'_, BigInt>>,
    length: &BigInt,
    default: &BigInt,
    lower: &BigInt,
    upper: &BigInt,
) -> BigInt {
    let Some(idx) = index else {
        return default.clone();
    };
    let normalized = if idx.is_negative() {
        idx.as_ref() + length
    } else {
        idx.into_owned()
    };
    if &normalized < lower {
        lower.clone()
    } else if &normalized > upper {
        upper.clone()
    } else {
        normalized
    }
}

/// Converts a slice bound to `Option<SliceBound>`, preserving arbitrary-precision integers.
///
/// Used for slice construction from both the `slice()` builtin and `[start:stop:step]` syntax.
pub(crate) fn value_to_slice_bound(value: &Value, vm: &mut VM<'_>) -> RunResult<Option<SliceBound>> {
    match value {
        Value::None => Ok(None),
        Value::Int(i) => Ok(Some(SliceBound::Small(*i))),
        Value::Bool(b) => Ok(Some(SliceBound::Small(i64::from(*b)))),
        _ if let Some(bi) = value.as_long_int(vm) => Ok(Some(
            bi.to_i64()
                .map_or_else(|| SliceBound::Big(bi.clone()), SliceBound::Small),
        )),
        _ => match value.py_index_impl_sync(vm)? {
            Some(index) => {
                defer_drop!(index, vm);
                let bound = match index {
                    Value::Int(i) => SliceBound::Small(*i),
                    Value::Bool(b) => SliceBound::Small(i64::from(*b)),
                    _ => {
                        let bi = index.as_long_int(vm).expect("py_index_impl validated an integer");
                        bi.to_i64()
                            .map_or_else(|| SliceBound::Big(bi.clone()), SliceBound::Small)
                    }
                };
                Ok(Some(bound))
            }
            None => Err(ExcType::type_error_slice_indices()),
        },
    }
}

/// Number of positions selected by normalized slice indices, including negative steps.
pub(super) fn slice_len(start: i64, stop: i64, step: i64) -> usize {
    let distance = if step > 0 { stop - start } else { start - stop };
    if distance > 0 {
        usize::try_from(distance.unsigned_abs().div_ceil(step.unsigned_abs())).expect("slice length fits usize")
    } else {
        0
    }
}

/// Converts a slice bound to `Option<i64>`, treating `None` as "no bound".
///
/// Used for the `start`/`end` arguments of sequence searches (`str.find`,
/// `bytes.startswith`, ...) that accept `None` for the same purpose.
pub(crate) fn value_to_option_i64(value: &Value, vm: &mut VM<'_>) -> RunResult<Option<i64>> {
    match value {
        Value::None => Ok(None),
        _ => match saturating_slice_index(value, vm)? {
            Some(index) => Ok(Some(index)),
            None => Err(ExcType::type_error_slice_indices()),
        },
    }
}

/// Positional arguments shared by `list.index` and `tuple.index`.
#[derive(FromArgs)]
#[from_args(name = "index", style = unpack)]
struct SequenceIndexArgs {
    #[from_args(pos_only)]
    value: Value,
    #[from_args(pos_only, default = Value::Int(0))]
    start: Value,
    #[from_args(pos_only, default = Value::Int(i64::MAX))]
    stop: Value,
}

/// Returns the search value and coerced bounds before the caller reads the sequence length.
pub(crate) fn sequence_index_args(args: ArgValues, name: &str, vm: &mut VM<'_>) -> RunResult<(Value, i64, i64)> {
    let SequenceIndexArgs { value, start, stop } =
        SequenceIndexArgs::from_args(args.reject_kwargs(name, vm.heap)?, vm)?;
    let bounds = (start, stop);
    defer_drop!(bounds, vm);
    let mut value = DropGuard::new(value, vm);
    let vm = value.ctx();
    let start = value_to_i64_bound(&bounds.0, vm)?;
    let stop = value_to_i64_bound(&bounds.1, vm)?;
    Ok((value.into_inner(), start, stop))
}

/// Converts a bound for searches that do not accept `None`, such as `list.index`.
pub(crate) fn value_to_i64_bound(value: &Value, vm: &mut VM<'_>) -> RunResult<i64> {
    saturating_slice_index(value, vm)?.ok_or_else(ExcType::type_error_slice_indices)
}

/// The `(start, end)` range of a `str` or `bytes` search, or `None` for a
/// `start` past `end`, where nothing is found — see [`search_range`].
pub(crate) type SearchRange = Option<(usize, usize)>;

/// The optional `start` and `end` of a `str` or `bytes` search, adjusted as
/// CPython's `ADJUST_INDICES` does: both are converted like
/// [`value_to_option_i64`], with negative bounds relative to `len` and clamped at zero.
/// `end` is also clamped at `len`.
///
/// `start` is not clamped at `len`, so a `start` past `end` stays apart from an
/// empty range at the end. That range is `None`: CPython finds nothing there,
/// not even the empty string, where the empty slice `s[start:end]` would match
/// it (`'abc'.find('', 4)` is `-1`, `'abc'.count('', 2, 1)` is `0`).
pub(crate) fn search_range(
    start: Option<&Value>,
    end: Option<&Value>,
    len: usize,
    vm: &mut VM<'_>,
) -> RunResult<SearchRange> {
    search_range_with_len(start, end, |_| len, vm)
}

/// Reads a mutable sequence's length after both bound conversions, which may resize it.
pub(crate) fn search_range_with_len<'h>(
    start: Option<&Value>,
    end: Option<&Value>,
    len: impl FnOnce(&VM<'h>) -> usize,
    vm: &mut VM<'h>,
) -> RunResult<SearchRange> {
    let start = start.map(|value| value_to_option_i64(value, vm)).transpose()?.flatten();
    let end = end.map(|value| value_to_option_i64(value, vm)).transpose()?.flatten();
    let len = len(vm);
    let start = match start.unwrap_or(0) {
        index if index < 0 => normalize_sequence_index(index, len),
        index => usize::try_from(index).unwrap_or(usize::MAX),
    };
    let end = end.map_or(len, |index| normalize_sequence_index(index, len));
    Ok((start <= end).then_some((start, end)))
}

/// CPython's `_PyEval_SliceIndex`: an `int`, or the `__index__` of an object
/// that has one, **saturated** to `i64` rather than raised on. `Ok(None)` means
/// the value is not `__index__`-able, leaving the `TypeError` to the caller,
/// whose wording depends on whether it also accepts `None`.
fn saturating_slice_index(value: &Value, vm: &mut VM<'_>) -> RunResult<Option<i64>> {
    match value {
        Value::Int(i) => Ok(Some(*i)),
        Value::Bool(b) => Ok(Some(i64::from(*b))),
        // Also catches an `__index__` that returns a `LongInt`, which the
        // recursion below funnels back through here.
        _ if let Some(index) = value.long_int_to_i64_saturating(vm) => Ok(Some(index)),
        _ => match value.py_index_impl_sync(vm)? {
            // Recurses exactly once: `py_index_impl` validates an int result, so
            // the arms above take it on the way back in.
            Some(index) => {
                defer_drop!(index, vm);
                saturating_slice_index(index, vm)
            }
            None => Ok(None),
        },
    }
}

/// Normalizes a slice index for a sequence of the given length.
///
/// Handles negative indices (counting from end) and clamps to `[lower, upper]`.
fn normalize_index(index: i64, length: i64, lower: i64, upper: i64) -> i64 {
    let normalized = if index < 0 { index + length } else { index };
    normalized.clamp(lower, upper)
}

impl<'h> PyTrait<'h> for HeapObjectRead<'h, Slice> {
    fn py_type(&self, _vm: &VM<'h>) -> TypeRef {
        Type::Slice.into()
    }

    fn py_eq_impl(&self, other: &Value, vm: &mut VM<'h>) -> RunResult<Option<bool>> {
        let Some(other) = other.read_as::<Slice>(vm.heap) else {
            return Ok(None);
        };
        Ok(Some(self.get(vm.heap) == other.get(vm.heap)))
    }

    fn py_hash(&self, vm: &mut VM<'h>) -> RunResult<Option<HashValue>> {
        let mut hasher = DefaultHasher::new();
        self.get(vm.heap).hash(&mut hasher);
        Ok(Some(HashValue::new(hasher.finish())))
    }

    fn py_repr_fmt(&self, f: &mut impl Write, vm: &mut VM<'h>, _heap_ids: &mut LazyHeapSet) -> RunResult<()> {
        f.write_str("slice(")?;
        match self.get(vm.heap) {
            Slice::Small {
                start,
                stop,
                step,
                present,
            } => {
                format_option_i64(f, ((*present & START_PRESENT) != 0).then_some(*start))?;
                f.write_str(", ")?;
                format_option_i64(f, ((*present & STOP_PRESENT) != 0).then_some(*stop))?;
                f.write_str(", ")?;
                format_option_i64(f, ((*present & STEP_PRESENT) != 0).then_some(*step))?;
            }
            Slice::Big(big) => {
                format_option_bigint(f, big.start.as_ref())?;
                f.write_str(", ")?;
                format_option_bigint(f, big.stop.as_ref())?;
                f.write_str(", ")?;
                format_option_bigint(f, big.step.as_ref())?;
            }
        }
        Ok(f.write_char(')')?)
    }

    fn py_getattr(&self, attr: &PyStr<'h>, vm: &mut VM<'h>) -> RunResult<Option<CallResult>> {
        let value = match (attr.static_string(vm), self.get(vm.heap)) {
            (Some(StaticStrings::Start), Slice::Small { start, present, .. }) => {
                option_i64_to_value(((*present & START_PRESENT) != 0).then_some(*start))
            }
            (Some(StaticStrings::Stop), Slice::Small { stop, present, .. }) => {
                option_i64_to_value(((*present & STOP_PRESENT) != 0).then_some(*stop))
            }
            (Some(StaticStrings::Step), Slice::Small { step, present, .. }) => {
                option_i64_to_value(((*present & STEP_PRESENT) != 0).then_some(*step))
            }
            (Some(StaticStrings::Start), Slice::Big(big)) => option_bigint_to_value(big.start.as_ref(), vm.heap),
            (Some(StaticStrings::Stop), Slice::Big(big)) => option_bigint_to_value(big.stop.as_ref(), vm.heap),
            (Some(StaticStrings::Step), Slice::Big(big)) => option_bigint_to_value(big.step.as_ref(), vm.heap),
            _ => return Ok(None),
        };
        Ok(Some(CallResult::Value(value)))
    }
}

pub(crate) struct PySliceImpl;

#[pyattrs]
impl<'heap> PyAttrs<'heap> for PySliceImpl {
    type Receiver = HeapObjectRead<'heap, Slice>;

    #[pymethod(Indices)]
    fn indices<'h>(slice: &HeapObjectRead<'h, Slice>, args: ArgValues, vm: &mut VM<'h>) -> RunResult<Value> {
        let len_val = args.get_one_arg("slice.indices", vm.heap)?;
        defer_drop!(len_val, vm);
        let len_int = len_val.py_index_sync(vm)?;
        defer_drop!(len_int, vm);

        let small_len = match len_int {
            Value::Int(i) => Some(*i),
            Value::Bool(b) => Some(i64::from(*b)),
            _ => len_int.as_long_int(vm).expect("py_index returned an integer").to_i64(),
        };

        if let Some(len) = small_len {
            if len < 0 {
                return Err(ExcType::value_error("length should not be negative"));
            }
            if matches!(slice.get(vm.heap), Slice::Small { .. }) {
                let (start, stop, step) = slice.get(vm.heap).indices_i64(len)?;
                return Ok(Tuple::three(
                    [Value::Int(start), Value::Int(stop), Value::Int(step)],
                    vm.heap,
                ));
            }
            let (start, stop, step) = slice.get(vm.heap).indices_bigint(&BigInt::from(len))?;
            return Ok(Tuple::three(
                [
                    LongInt::new(start).into_value(vm.heap),
                    LongInt::new(stop).into_value(vm.heap),
                    LongInt::new(step).into_value(vm.heap),
                ],
                vm.heap,
            ));
        }

        let len_bi = len_int.as_long_int(vm).expect("py_index returned an integer");
        if len_bi.is_negative() {
            return Err(ExcType::value_error("length should not be negative"));
        }
        let (start, stop, step) = slice.get(vm.heap).indices_bigint(len_bi)?;
        Ok(Tuple::three(
            [
                LongInt::new(start).into_value(vm.heap),
                LongInt::new(stop).into_value(vm.heap),
                LongInt::new(step).into_value(vm.heap),
            ],
            vm.heap,
        ))
    }
}

impl HeapItem for Slice {
    fn py_dec_ref_ids(&mut self, _stack: &mut Vec<HeapId>) {
        // Slice doesn't contain heap references, nothing to do
    }
}

/// Converts an `Option<i64>` to a `Value` (`None` or `Int`).
pub(crate) fn option_i64_to_value(opt: Option<i64>) -> Value {
    match opt {
        Some(i) => Value::Int(i),
        None => Value::None,
    }
}

/// Converts an `Option<&BigInt>` to a `Value` (`None`, `Int`, or `LongInt`).
fn option_bigint_to_value(opt: Option<&BigInt>, heap: &Heap) -> Value {
    match opt {
        Some(bi) => LongInt::new(bi.clone()).into_value(heap),
        None => Value::None,
    }
}

/// Formats an `Option<i64>` for repr output (`None` or the integer).
fn format_option_i64(f: &mut impl Write, value: Option<i64>) -> RunResult<()> {
    match value {
        Some(i) => Ok(write!(f, "{i}")?),
        None => Ok(f.write_str("None")?),
    }
}

/// Formats an `Option<&BigInt>` for repr output (`None` or the integer with digit limit).
fn format_option_bigint(f: &mut impl Write, value: Option<&BigInt>) -> RunResult<()> {
    match value {
        Some(bi) => bigint_repr_fmt(bi, f),
        None => Ok(f.write_str("None")?),
    }
}

/// Applies a Python `slice` to an iterator and collects the result.
///
/// This is the shared back-end for `[start:stop:step]` indexing on every
/// sequence type — `str`, `bytes`, `list`, `tuple` — that wants to evaluate
/// the slice eagerly into a new container. (`range` is the exception: it
/// composes the slice symbolically into a new `Range`, so it doesn't go
/// through here.)
///
/// `collect_map` is applied **after** the slicing logic, so per-item work
/// (e.g. `clone_with_heap` for heap-allocated `Value`s) only runs on items
/// that survive the slice. Use `|x| x` when no transform is needed.
pub(crate) fn slice_collect_iterator<Iter: DoubleEndedIterator + Clone, U, T: FromIterator<U>>(
    vm: &VM<'_>,
    slice: &Slice,
    iter: Iter,
    collect_map: impl Fn(Iter::Item) -> U,
) -> RunResult<T> {
    let length = iter.clone().count();
    let (start, stop, step) = slice.indices(length)?;

    let mut i = 0usize;
    let final_collect_op = |item| -> RunResult<U> {
        vm.heap.tracker().check_time_every(i)?;
        i += 1;
        Ok(collect_map(item))
    };

    if step > 0 {
        // saturate at usize::MAX - will take just the first item if step is too large for usize
        let step: usize = step.try_into().unwrap_or(usize::MAX);
        // with step > 0, slice.indices() guarantee 0 <= start/stop <= length
        let start = start
            .try_into()
            .expect("slice.indices() guarantees start >= 0 for step > 0");
        let stop = stop
            .try_into()
            .expect("slice.indices() guarantees stop >= 0 for step > 0");
        iter.take(stop)
            .skip(start)
            .step_by(step)
            .map(final_collect_op)
            .collect()
    } else {
        // step < 0, iterate backward
        let step: usize = step.unsigned_abs().try_into().unwrap_or(usize::MAX);

        // the +1 is because when reverse iterating, at index 'start' we want to include the item at start,
        // which means we need to skip 'length - start - 1' items from the end. Similar for stop.
        //
        // Both start and stop can be in the range [-1, length-1] for negative step, so after the +1 they are
        // known to be positive and can convert to usize (saturating if needed)
        let normalized_start = length.saturating_sub(start.saturating_add(1).try_into().unwrap_or(usize::MAX));
        let normalized_stop = length.saturating_sub(stop.saturating_add(1).try_into().unwrap_or(usize::MAX));

        iter.rev()
            .take(normalized_stop)
            .skip(normalized_start)
            .step_by(step)
            .map(final_collect_op)
            .collect()
    }
}

/// Normalizes a Python-style index (allowing negative indexing) by adding `length` if negative,
/// and then clamping to the range `[0, length]`.
pub(crate) fn normalize_sequence_index(index: i64, len: usize) -> usize {
    if index < 0 {
        let abs_index = index.unsigned_abs().try_into().unwrap_or(usize::MAX);
        len.saturating_sub(abs_index)
    } else {
        usize::try_from(index).unwrap_or(len).min(len)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Hash, serde::Serialize)]
    struct LegacySlice {
        start: Option<i64>,
        stop: Option<i64>,
        step: Option<i64>,
    }

    #[test]
    fn small_slice_cbor_and_hash_match_legacy() {
        let legacy = LegacySlice {
            start: Some(-5),
            stop: None,
            step: Some(2),
        };
        let legacy_bytes = minicbor_serde::to_vec(&legacy).unwrap();
        let decoded: Slice = minicbor_serde::from_slice(&legacy_bytes).unwrap();
        assert_eq!(decoded, Slice::new(Some(-5), None, Some(2)));
        assert_eq!(minicbor_serde::to_vec(&decoded).unwrap(), legacy_bytes);

        let mut legacy_hasher = DefaultHasher::new();
        legacy.hash(&mut legacy_hasher);
        let mut new_hasher = DefaultHasher::new();
        decoded.hash(&mut new_hasher);
        assert_eq!(new_hasher.finish(), legacy_hasher.finish());
    }

    #[test]
    fn big_slice_cbor_round_trips() {
        let big = Slice::from_bounds(
            None,
            Some(SliceBound::Big(BigInt::from(1_i64) << 100)),
            Some(SliceBound::Small(-1)),
        );
        let bytes = minicbor_serde::to_vec(&big).unwrap();
        let decoded: Slice = minicbor_serde::from_slice(&bytes).unwrap();
        assert_eq!(decoded, big);
    }
}
