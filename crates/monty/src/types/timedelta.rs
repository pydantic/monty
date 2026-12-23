//! Python `datetime.timedelta` implementation.
//!
//! Monty stores timedeltas using `jiff::SignedDuration`, while preserving CPython's
//! normalized `(days, seconds, microseconds)` semantics for constructors, arithmetic,
//! and formatting.

use std::{
    cmp::Ordering,
    collections::hash_map::DefaultHasher,
    fmt::Write,
    hash::{Hash, Hasher},
};

use jiff::SignedDuration;
use monty_macros::pyattrs;
use monty_types::{MontyTimeDelta, ResourceTracker};
use num_bigint::BigInt;
use num_integer::Integer;
use num_traits::{Signed, ToPrimitive, Zero};
use serde::{Deserialize, Deserializer, Serialize, Serializer, de::Error};

use crate::{
    args::{ArgValues, FromArgs, FromValue, FromValueFail},
    bytecode::{CallResult, VM},
    comparison::RichCompareOp,
    exception_private::{ExcType, ExcTypeExt, RunError, RunResult, SimpleException},
    hash::HashValue,
    heap::{Heap, HeapId, HeapItem, HeapObjectRead, HeapReadOutput},
    intern::StaticStrings,
    py_attrs::PyAttrs,
    types::{
        LazyHeapSet, PyTrait, Tuple, Type, TypeRef, date, datetime, long_int, numeric::float_exact_ratio, str::PyStr,
    },
    value::Value,
};

/// Minimum allowed day magnitude for `timedelta`.
pub(crate) const MIN_TIMEDELTA_DAYS: i32 = -999_999_999;
/// Maximum allowed day magnitude for `timedelta`.
pub(crate) const MAX_TIMEDELTA_DAYS: i32 = 999_999_999;

const DAY_SECONDS: i32 = 86_400;
pub(crate) const SECONDS_PER_HOUR: i32 = 3_600;
pub(crate) const SECONDS_PER_MINUTE: i32 = 60;
pub(crate) const MICROSECONDS_PER_SECOND: i128 = 1_000_000;
const MILLISECONDS_PER_SECOND: i128 = 1_000;
pub(crate) const DAY_MICROSECONDS: i128 = (DAY_SECONDS as i128) * MICROSECONDS_PER_SECOND;
const HOUR_MICROSECONDS: i128 = (SECONDS_PER_HOUR as i128) * MICROSECONDS_PER_SECOND;
const MINUTE_MICROSECONDS: i128 = (SECONDS_PER_MINUTE as i128) * MICROSECONDS_PER_SECOND;

/// `datetime.timedelta` storage backed by `jiff::SignedDuration`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct TimeDelta(pub(crate) SignedDuration);

impl Hash for TimeDelta {
    fn hash<H: Hasher>(&self, state: &mut H) {
        let (seconds, nanos) = duration_parts(self.0);
        seconds.hash(state);
        nanos.hash(state);
    }
}

impl Serialize for TimeDelta {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        duration_parts(self.0).serialize(serializer)
    }
}

impl<'de> Deserialize<'de> for TimeDelta {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let (seconds, nanos) = <(i64, i32)>::deserialize(deserializer)?;
        let duration = SignedDuration::from_secs(seconds)
            .checked_add(SignedDuration::new(0, nanos))
            .ok_or_else(|| D::Error::custom("TimeDelta out of bounds"))?;
        Ok(Self(duration))
    }
}

/// The floor-based seconds and positive nanoseconds used by existing dumps and hashes.
fn duration_parts(duration: SignedDuration) -> (i64, i32) {
    let nanos = duration.as_nanos();
    (
        i64::try_from(nanos.div_euclid(1_000_000_000)).expect("bounded timedelta seconds"),
        i32::try_from(nanos.rem_euclid(1_000_000_000)).expect("subsecond nanoseconds"),
    )
}

/// Creates a normalized timedelta value from CPython components.
pub(crate) fn new(days: i32, seconds: i32, microseconds: i32) -> RunResult<TimeDelta> {
    if !(MIN_TIMEDELTA_DAYS..=MAX_TIMEDELTA_DAYS).contains(&days) {
        return Err(SimpleException::new_msg(
            ExcType::OverflowError,
            format!("days={days}; must have magnitude <= 999999999"),
        )
        .into());
    }
    if !(0..DAY_SECONDS).contains(&seconds)
        || !(0..i32::try_from(MICROSECONDS_PER_SECOND).unwrap()).contains(&microseconds)
    {
        return Err(SimpleException::new_msg(ExcType::ValueError, "timedelta normalized fields out of range").into());
    }
    let total_microseconds =
        i128::from(days) * DAY_MICROSECONDS + i128::from(seconds) * MICROSECONDS_PER_SECOND + i128::from(microseconds);
    from_total_microseconds(total_microseconds)
}

/// Returns CPython normalized `(days, seconds, microseconds)` components.
#[must_use]
pub(crate) fn components(delta: &TimeDelta) -> (i32, i32, i32) {
    let total_microseconds = total_microseconds(delta);
    let days = total_microseconds.div_euclid(DAY_MICROSECONDS);
    let rem = total_microseconds.rem_euclid(DAY_MICROSECONDS);
    let seconds = rem / MICROSECONDS_PER_SECOND;
    let micros = rem % MICROSECONDS_PER_SECOND;
    (
        i32::try_from(days).expect("timedelta day range fits CPython i32 day bounds"),
        i32::try_from(seconds).expect("seconds are bounded by one day"),
        i32::try_from(micros).expect("microseconds are bounded by one second"),
    )
}

/// The host-value form of a timedelta: CPython's normalised `days`, `seconds` and `microseconds`.
#[must_use]
pub(crate) fn to_monty_timedelta(delta: &TimeDelta) -> MontyTimeDelta {
    let (days, seconds, microseconds) = components(delta);
    MontyTimeDelta {
        days,
        seconds,
        microseconds,
    }
}

/// Returns the duration as total microseconds.
#[must_use]
pub(crate) fn total_microseconds(delta: &TimeDelta) -> i128 {
    delta.0.as_micros()
}

/// Divides two microsecond counts with a single rounding, as CPython's integer division does.
///
/// The caller has checked for a zero divisor. Keep the common case allocation-free when
/// both counts are exactly representable as floats.
pub(crate) fn microsecond_ratio(lhs: i128, rhs: i128, tracker: &ResourceTracker) -> RunResult<f64> {
    if lhs.unsigned_abs() <= 1 << f64::MANTISSA_DIGITS && rhs.unsigned_abs() <= 1 << f64::MANTISSA_DIGITS {
        return Ok(lhs as f64 / rhs as f64);
    }
    long_int::bigint_true_divide(&BigInt::from(lhs), &BigInt::from(rhs), tracker)
}

/// Returns total seconds only when exact (no microseconds), otherwise `None`.
#[must_use]
pub(crate) fn exact_total_seconds(delta: &TimeDelta) -> Option<i128> {
    let (days, seconds, microseconds) = components(delta);
    if microseconds == 0 {
        Some(i128::from(days) * i128::from(DAY_SECONDS) + i128::from(seconds))
    } else {
        None
    }
}

/// Exposes the elapsed duration for datetime/date arithmetic.
#[must_use]
pub(crate) fn signed_duration(delta: &TimeDelta) -> SignedDuration {
    delta.0
}

/// Divides a timedelta by an integer divisor using CPython's rounding rule.
///
/// CPython rounds to the nearest microsecond with ties going to the even result,
/// rather than truncating toward zero.
#[must_use]
pub(crate) fn div_microseconds_round_ties_even(total_microseconds: i128, divisor: i128) -> i128 {
    debug_assert_ne!(divisor, 0);

    let negative = total_microseconds.is_negative() ^ divisor.is_negative();
    let numerator = total_microseconds.abs();
    let denominator = divisor.abs();
    let quotient = numerator / denominator;
    let remainder = numerator % denominator;

    let rounded = match (remainder * 2).cmp(&denominator) {
        Ordering::Less => quotient,
        Ordering::Greater => quotient + 1,
        Ordering::Equal => {
            if quotient % 2 == 0 {
                quotient
            } else {
                quotient + 1
            }
        }
    };

    if negative { -rounded } else { rounded }
}

/// Multiplies or divides a timedelta by a float, as CPython does.
///
/// The microsecond total is scaled by the float's exact integer ratio and rounded half
/// to even, so `timedelta(microseconds=5) * 0.5` is two microseconds.
fn scale_by_float(delta: &TimeDelta, factor: f64, divide: bool) -> RunResult<TimeDelta> {
    let (ratio_numerator, exponent) = float_exact_ratio(factor)?;
    let ratio_denominator = BigInt::from(1u8) << exponent;
    let microseconds = BigInt::from(total_microseconds(delta));
    let (numerator, denominator) = if divide {
        (microseconds * ratio_denominator, ratio_numerator)
    } else {
        (microseconds * ratio_numerator, ratio_denominator)
    };
    if denominator.is_zero() {
        return Err(ExcType::zero_division().into());
    }
    // The floored remainder takes the divisor's sign, so compare magnitudes against half.
    let (quotient, remainder) = numerator.div_mod_floor(&denominator);
    let rounded = match (remainder.abs() << 1u8).cmp(&denominator.abs()) {
        Ordering::Greater => quotient + 1u8,
        Ordering::Equal if quotient.is_odd() => quotient + 1u8,
        _ => quotient,
    };
    let total = rounded.to_i128().ok_or_else(ExcType::overflow_c_int)?;
    from_total_microseconds(total)
}

/// Builds a normalized timedelta from an arbitrary microsecond count.
///
/// Like CPython, a day count outside C `int` fails the conversion to `int`
/// before the `timedelta` range check can report it.
pub(crate) fn from_total_microseconds(total_microseconds: i128) -> RunResult<TimeDelta> {
    let days = i32::try_from(total_microseconds.div_euclid(DAY_MICROSECONDS)).map_err(|_| ExcType::overflow_c_int())?;
    if !(MIN_TIMEDELTA_DAYS..=MAX_TIMEDELTA_DAYS).contains(&days) {
        return Err(SimpleException::new_msg(
            ExcType::OverflowError,
            format!("days={days}; must have magnitude <= 999999999"),
        )
        .into());
    }

    let seconds = total_microseconds.div_euclid(MICROSECONDS_PER_SECOND);
    let micros = total_microseconds.rem_euclid(MICROSECONDS_PER_SECOND);

    let seconds = i64::try_from(seconds)
        .map_err(|_| SimpleException::new_msg(ExcType::OverflowError, "timedelta value out of range"))?;
    let nanos = i32::try_from(micros * MILLISECONDS_PER_SECOND)
        .expect("microsecond remainder is in 0..1_000_000 and fits i32 nanoseconds");

    let delta = SignedDuration::new(seconds, nanos);
    Ok(TimeDelta(delta))
}

/// Total microseconds of a `timedelta` divisor, or `None` if `other` is not one.
///
/// The zero check lives here so `/`, `//`, `%` and `divmod` all raise the same
/// `ZeroDivisionError` rather than each repeating it.
pub(crate) fn rhs_microseconds(other: &Value, vm: &VM<'_>) -> RunResult<Option<i128>> {
    let Some(rhs) = other.get_as::<TimeDelta>(vm.heap) else {
        return Ok(None);
    };
    let total = total_microseconds(rhs);
    if total == 0 {
        return Err(ExcType::zero_division().into());
    }
    Ok(Some(total))
}

/// Wraps a `td // td` quotient as a Python int.
///
/// Dividing by `timedelta.resolution` counts every microsecond in the range, so
/// the quotient reaches ~8.6e19 and overflows `i64` — hence the `LongInt` arm.
pub(crate) fn int_from_microseconds(quotient: i128, heap: &Heap) -> Value {
    match i64::try_from(quotient) {
        Ok(quotient) => Value::Int(quotient),
        Err(_) => long_int::wide_i128_into_value(quotient, heap),
    }
}

/// Python's floor division and remainder for `i128`.
///
/// Rust's `/` truncates toward zero and `div_euclid` forces a positive
/// remainder; Python floors and gives the remainder the *divisor's* sign, so
/// `3 // -2` is `-2` remainder `-1`. Callers must reject a zero divisor first;
/// both operands are microsecond counts, far inside `i128`, so neither step
/// can overflow.
pub(crate) fn floor_div_rem(total: i128, divisor: i128) -> (i128, i128) {
    let quotient = total / divisor;
    let remainder = total % divisor;
    if remainder != 0 && (remainder < 0) != (divisor < 0) {
        (quotient - 1, remainder + divisor)
    } else {
        (quotient, remainder)
    }
}

/// Allocates a `timedelta` from a microsecond count known to be in range.
///
/// Used for the class constants (`resolution`, `min`, `max`) and by
/// `utcoffset()`; anything derived from user input must go through [`new`] or
/// [`from_total_microseconds`] so the overflow is reported rather than panicked.
pub(crate) fn allocate_micros(total_microseconds: i128, heap: &Heap) -> Value {
    // drop-lint: ignore call std::result::Result<types::timedelta::TimeDelta, exception_private::RunError> --
    // TODO: triage
    let delta = from_total_microseconds(total_microseconds).expect("caller guarantees an in-range timedelta");
    Value::allocate(delta, heap)
}

/// Creates a `timedelta` from constructor arguments.
///
/// Supports positional or keyword arguments
/// `days`, `seconds`, `microseconds`, `milliseconds`, `minutes`, `hours`, `weeks`.
pub(crate) fn init(vm: &mut VM<'_>, args: ArgValues) -> RunResult<Value> {
    let TimedeltaArgs {
        days,
        seconds,
        microseconds,
        milliseconds,
        minutes,
        hours,
        weeks,
    } = TimedeltaArgs::from_args(args, vm)?;

    let total_microseconds = sum_components([
        (microseconds, 1),
        (milliseconds, MILLISECONDS_PER_SECOND),
        (seconds, MICROSECONDS_PER_SECOND),
        (minutes, MINUTE_MICROSECONDS),
        (hours, HOUR_MICROSECONDS),
        (days, DAY_MICROSECONDS),
        (weeks, 7 * DAY_MICROSECONDS),
    ])?;

    let delta = from_total_microseconds(total_microseconds)?;
    Ok(Value::allocate(delta, vm.heap))
}

/// Argument shape for `timedelta(days=0, seconds=0, microseconds=0, milliseconds=0, minutes=0, hours=0, weeks=0)`.
///
/// All seven parameters are positional-or-keyword and default to 0 so an empty `timedelta()` is legal.
#[derive(FromArgs)]
#[from_args(name = "timedelta", style = c_named, at_most_total)]
struct TimedeltaArgs {
    #[from_args(default)]
    days: DeltaComponent,
    #[from_args(default)]
    seconds: DeltaComponent,
    #[from_args(default)]
    microseconds: DeltaComponent,
    #[from_args(default)]
    milliseconds: DeltaComponent,
    #[from_args(default)]
    minutes: DeltaComponent,
    #[from_args(default)]
    hours: DeltaComponent,
    #[from_args(default)]
    weeks: DeltaComponent,
}

/// One `timedelta(...)` constructor component.
///
/// Carries its own `FromValue` impl because the overflow semantics are
/// timedelta-specific: ints wider than i64 raise CPython's
/// `OverflowError: Python int too large to convert to C int`.
#[derive(Clone, Copy)]
enum DeltaComponent {
    Int(i64),
    Float(f64),
}

impl Default for DeltaComponent {
    fn default() -> Self {
        Self::Int(0)
    }
}

impl FromValue for DeltaComponent {
    const EXPECTED_TYPE_NAME: Option<&'static str> = Some("int");

    fn from_value(value: Value, vm: &mut VM<'_>) -> Result<Self, FromValueFail> {
        match value {
            Value::Bool(b) => Ok(Self::Int(i64::from(b))),
            Value::Int(i) => Ok(Self::Int(i)),
            Value::Float(f) => Ok(Self::Float(f)),
            _ if value.as_long_int(vm).is_some() => {
                value.drop_with(vm);
                Err(FromValueFail::Raise(ExcType::overflow_c_int()))
            }
            other => Err(FromValueFail::WrongType(other)),
        }
    }

    fn type_error(got: &str) -> RunError {
        ExcType::type_error_not_integer(got)
    }
}

/// Sums `(component, microseconds per unit)` pairs as CPython's `accum` does.
///
/// The whole part of each float is added exactly. The sub-microsecond remainders are
/// added as floats, in the order of `components`, and rounded once at the end.
#[expect(
    clippy::cast_possible_truncation,
    reason = "a scaled fraction is below one week in microseconds"
)]
fn sum_components(components: [(DeltaComponent, i128); 7]) -> RunResult<i128> {
    let mut total = 0_i128;
    let mut remainder = 0.0_f64;
    for (component, unit) in components {
        let whole = match component {
            DeltaComponent::Int(value) => i128::from(value),
            DeltaComponent::Float(value) => {
                let scaled_fraction = value.fract() * unit as f64;
                remainder += scaled_fraction.fract();
                total += scaled_fraction as i128;
                float_whole_part(value)?
            }
        };
        // `float_whole_part` bounds `whole`, so seven scaled components fit in i128.
        total += whole * unit;
    }
    Ok(total + round_remainder(remainder, total))
}

/// Truncates a float component to an integer, with the errors of CPython's `int(float)`.
///
/// Magnitudes above `2**80` are out of range even in microseconds. Rejecting them here
/// keeps the i128 sum in [`sum_components`] from overflowing.
fn float_whole_part(value: f64) -> RunResult<i128> {
    if value.is_nan() {
        Err(ExcType::value_error_float_nan_to_integer())
    } else if value.is_infinite() {
        Err(ExcType::overflow_float_infinity_to_integer())
    } else {
        value
            .to_i128()
            .filter(|whole| whole.unsigned_abs() <= 1 << 80)
            .ok_or_else(ExcType::overflow_c_int)
    }
}

/// Rounds the summed remainders to whole microseconds, with ties to an even `total + result`.
#[expect(
    clippy::cast_possible_truncation,
    clippy::float_cmp,
    reason = "the sum of seven fractions is small, and a tie is exactly one half"
)]
fn round_remainder(remainder: f64, total: i128) -> i128 {
    let rounded = remainder.round_ties_even() as i128;
    let is_tie = remainder.fract().abs() == 0.5;
    if is_tie && total.is_odd() {
        // The even neighbour of the remainder makes the total odd, so take the other one.
        if rounded as f64 > remainder {
            rounded - 1
        } else {
            rounded + 1
        }
    } else {
        rounded
    }
}

/// Formats a `TimeDelta` as its Python `repr()` string, e.g. `"datetime.timedelta(days=1, seconds=3600)"`.
///
/// Shared by `TimeDelta::py_repr_fmt` and `timezone.rs` for formatting offsets.
#[must_use]
pub(crate) fn format_repr(delta: &TimeDelta) -> String {
    let (days, seconds, microseconds) = components(delta);
    if days == 0 && seconds == 0 && microseconds == 0 {
        return "datetime.timedelta(0)".to_owned();
    }

    let mut repr = String::from("datetime.timedelta(");
    let mut first = true;
    if days != 0 {
        write!(repr, "days={days}").expect("writing to String cannot fail");
        first = false;
    }
    if seconds != 0 {
        if !first {
            repr.push_str(", ");
        }
        write!(repr, "seconds={seconds}").expect("writing to String cannot fail");
        first = false;
    }
    if microseconds != 0 {
        if !first {
            repr.push_str(", ");
        }
        write!(repr, "microseconds={microseconds}").expect("writing to String cannot fail");
    }
    repr.push(')');
    repr
}

impl HeapItem for TimeDelta {
    fn py_dec_ref_ids(&mut self, _stack: &mut Vec<HeapId>) {}
}

/// `HeapRead`-based dispatch for `TimeDelta`, enabling the `HeapReadOutput` enum to
/// delegate `PyTrait` calls to heap-resident timedeltas.
impl<'h> PyTrait<'h> for HeapObjectRead<'h, TimeDelta> {
    fn py_type(&self, _vm: &VM<'h>) -> TypeRef {
        Type::TimeDelta.into()
    }

    fn py_eq_impl(&self, other: &Value, vm: &mut VM<'h>) -> RunResult<Option<bool>> {
        let Some(other) = other.read_as::<TimeDelta>(vm.heap) else {
            return Ok(None);
        };
        Ok(Some(
            total_microseconds(self.get(vm.heap)) == total_microseconds(other.get(vm.heap)),
        ))
    }

    fn py_hash(&self, vm: &mut VM<'h>) -> RunResult<Option<HashValue>> {
        let mut hasher = DefaultHasher::new();
        self.get(vm.heap).hash(&mut hasher);
        Ok(Some(HashValue::new(hasher.finish())))
    }

    fn py_richcompare_impl(&self, other: &Value, op: RichCompareOp, vm: &mut VM<'h>) -> RunResult<Value> {
        if let Some(HeapReadOutput::TimeDelta(other)) = other.read_heap(vm) {
            Ok(op.apply(Some(
                total_microseconds(self.get(vm.heap)).cmp(&total_microseconds(other.get(vm.heap))),
            )))
        } else {
            Ok(Value::NotImplemented)
        }
    }

    fn py_bool(&self, vm: &mut VM<'h>) -> RunResult<CallResult> {
        Ok(CallResult::Value(Value::Bool(
            total_microseconds(self.get(vm.heap)) != 0,
        )))
    }

    fn py_repr_fmt(&self, f: &mut impl Write, vm: &mut VM<'h>, _heap_ids: &mut LazyHeapSet) -> RunResult<()> {
        f.write_str(&format_repr(self.get(vm.heap)))?;
        Ok(())
    }

    fn py_str(&self, vm: &mut VM<'h>) -> RunResult<Value> {
        let (days, seconds, microseconds) = components(self.get(vm.heap));
        let hours = seconds / SECONDS_PER_HOUR;
        let minutes = (seconds % SECONDS_PER_HOUR) / SECONDS_PER_MINUTE;
        let second = seconds % SECONDS_PER_MINUTE;
        let time = if microseconds == 0 {
            format!("{hours}:{minutes:02}:{second:02}")
        } else {
            format!("{hours}:{minutes:02}:{second:02}.{microseconds:06}")
        };

        let s = if days == 0 {
            time
        } else {
            let day_word = if days.abs() == 1 { "day" } else { "days" };
            format!("{days} {day_word}, {time}")
        };
        Ok(Value::from_str(s, vm.heap))
    }

    fn py_abs_impl(&self, vm: &mut VM<'h>) -> RunResult<Option<Value>> {
        let delta = from_total_microseconds(total_microseconds(self.get(vm.heap)).abs())?;
        Ok(Some(Value::allocate(delta, vm.heap)))
    }

    /// Negation can overflow because the upper bound includes a partial day
    /// beyond `999999999` days, while the lower bound is exactly `-999999999` days.
    fn py_neg_impl(&self, vm: &mut VM<'h>) -> RunResult<Option<Value>> {
        let negated = from_total_microseconds(-total_microseconds(self.get(vm.heap)))?;
        Ok(Some(Value::allocate(negated, vm.heap)))
    }

    /// `+delta` is the identity, so hand back this same immutable value. The
    /// caller owns the result, hence the extra reference.
    fn py_pos_impl(&self, vm: &mut VM<'h>) -> RunResult<Option<Value>> {
        Ok(Some(self.clone_value(vm.heap)))
    }

    fn py_add_impl(&self, other: &Value, vm: &mut VM<'h>) -> RunResult<Option<Value>> {
        match other.read_heap(vm) {
            Some(HeapReadOutput::Date(other)) => {
                date::py_add(*other.get(vm.heap), *self.get(vm.heap), vm.heap).map(Some)
            }
            Some(HeapReadOutput::DateTime(other)) => {
                let other = other.get(vm.heap).clone();
                let value = *self.get(vm.heap);
                datetime::py_add(&other, &value, vm.heap).map(Some)
            }
            Some(HeapReadOutput::TimeDelta(other)) => {
                let total = total_microseconds(self.get(vm.heap)) + total_microseconds(other.get(vm.heap));
                let result = from_total_microseconds(total)?;
                Ok(Some(Value::allocate(result, vm.heap)))
            }
            _ => Ok(None),
        }
    }

    fn py_sub_impl(&self, other: &Value, vm: &mut VM<'h>) -> RunResult<Option<Value>> {
        let Some(other) = other.read_as::<TimeDelta>(vm.heap) else {
            return Ok(None);
        };
        let total = total_microseconds(self.get(vm.heap)) - total_microseconds(other.get(vm.heap));
        let result = from_total_microseconds(total)?;
        Ok(Some(Value::allocate(result, vm.heap)))
    }

    fn py_mul_impl(&self, other: &Value, vm: &mut VM<'h>) -> RunResult<Option<Value>> {
        let multiplier = match other {
            Value::Int(value) => i128::from(*value),
            Value::Bool(value) => i128::from(*value),
            Value::Float(factor) => {
                let result = scale_by_float(self.get(vm.heap), *factor, false)?;
                return Ok(Some(Value::allocate(result, vm.heap)));
            }
            _ => return Ok(None),
        };
        let total = total_microseconds(self.get(vm.heap))
            .checked_mul(multiplier)
            .ok_or_else(ExcType::overflow_c_int)?;
        let result = from_total_microseconds(total)?;
        Ok(Some(Value::allocate(result, vm.heap)))
    }

    fn py_rmul_impl(&self, other: &Value, vm: &mut VM<'h>) -> RunResult<Option<Value>> {
        self.py_mul_impl(other, vm)
    }

    fn py_truediv_impl(&self, other: &Value, vm: &mut VM<'h>) -> RunResult<Option<Value>> {
        // `td / td` is a plain ratio, so it yields a float rather than a duration.
        if let Some(rhs) = rhs_microseconds(other, vm)? {
            let ratio = microsecond_ratio(total_microseconds(self.get(vm.heap)), rhs, vm.heap.tracker())?;
            return Ok(Some(Value::Float(ratio)));
        }
        let divisor = match other {
            Value::Int(0) | Value::Bool(false) => return Err(ExcType::zero_division().into()),
            Value::Int(value) => i128::from(*value),
            Value::Bool(true) => 1,
            Value::Float(divisor) => {
                let result = scale_by_float(self.get(vm.heap), *divisor, true)?;
                return Ok(Some(Value::allocate(result, vm.heap)));
            }
            _ => return Ok(None),
        };
        let total = total_microseconds(self.get(vm.heap));
        let result = div_microseconds_round_ties_even(total, divisor);
        let result = from_total_microseconds(result)?;
        Ok(Some(Value::allocate(result, vm.heap)))
    }

    fn py_floordiv_impl(&self, other: &Value, vm: &mut VM<'h>) -> RunResult<Option<Value>> {
        // `td // td` counts whole divisors, so it yields an int.
        if let Some(rhs) = rhs_microseconds(other, vm)? {
            let (quotient, _) = floor_div_rem(total_microseconds(self.get(vm.heap)), rhs);
            return Ok(Some(int_from_microseconds(quotient, vm.heap)));
        }
        let divisor = match other {
            Value::Int(0) | Value::Bool(false) => return Err(ExcType::zero_division().into()),
            Value::Int(value) => i128::from(*value),
            Value::Bool(true) => 1,
            _ => return Ok(None),
        };
        let total = total_microseconds(self.get(vm.heap));
        let (quotient, _) = floor_div_rem(total, divisor);
        let result = from_total_microseconds(quotient)?;
        Ok(Some(Value::allocate(result, vm.heap)))
    }

    fn py_mod_impl(&self, other: &Value, vm: &mut VM<'h>) -> RunResult<Option<Value>> {
        // Only defined against another timedelta; `td % int` is a TypeError in
        // CPython, so anything else falls through to the caller's error.
        let Some(rhs) = rhs_microseconds(other, vm)? else {
            return Ok(None);
        };
        let (_, remainder) = floor_div_rem(total_microseconds(self.get(vm.heap)), rhs);
        let result = from_total_microseconds(remainder)?;
        Ok(Some(Value::allocate(result, vm.heap)))
    }

    fn py_divmod_impl(&self, other: &Value, vm: &mut VM<'h>) -> RunResult<Option<Value>> {
        // Like `%`, only defined against another timedelta. It pairs the whole
        // count `//` yields with the duration `%` leaves over.
        let Some(rhs) = rhs_microseconds(other, vm)? else {
            return Ok(None);
        };
        let (quotient, remainder) = floor_div_rem(total_microseconds(self.get(vm.heap)), rhs);
        let quotient = int_from_microseconds(quotient, vm.heap);
        let remainder = allocate_micros(remainder, vm.heap);
        Ok(Some(Tuple::two([quotient, remainder], vm.heap)))
    }

    fn py_getattr(&self, attr: &PyStr<'h>, vm: &mut VM<'h>) -> RunResult<Option<CallResult>> {
        let (days, seconds, microseconds) = components(self.get(vm.heap));
        match attr.static_string(vm) {
            Some(StaticStrings::Days) => Ok(Some(CallResult::Value(Value::Int(i64::from(days))))),
            Some(StaticStrings::Seconds) => Ok(Some(CallResult::Value(Value::Int(i64::from(seconds))))),
            Some(StaticStrings::Microseconds) => Ok(Some(CallResult::Value(Value::Int(i64::from(microseconds))))),
            _ => Ok(None),
        }
    }
}

pub(crate) struct PyTimeDeltaImpl;

#[pyattrs]
impl<'heap> PyAttrs<'heap> for PyTimeDeltaImpl {
    type Receiver = HeapObjectRead<'heap, TimeDelta>;

    #[pymethod(TotalSeconds)]
    fn total_seconds<'h>(
        value: &mut HeapObjectRead<'h, TimeDelta>,
        args: ArgValues,
        vm: &mut VM<'h>,
    ) -> RunResult<Value> {
        let td = *value.get(vm.heap);
        args.check_zero_args("timedelta.total_seconds", vm.heap)?;
        let seconds = microsecond_ratio(total_microseconds(&td), MICROSECONDS_PER_SECOND, vm.heap.tracker())?;
        Ok(Value::Float(seconds))
    }

    #[pyvalue(Min)]
    fn min(vm: &mut VM<'_>) -> Value {
        allocate_micros(i128::from(MIN_TIMEDELTA_DAYS) * DAY_MICROSECONDS, vm.heap)
    }

    #[pyvalue(Max)]
    fn max(vm: &mut VM<'_>) -> Value {
        allocate_micros((i128::from(MAX_TIMEDELTA_DAYS) + 1) * DAY_MICROSECONDS - 1, vm.heap)
    }

    #[pyvalue(Resolution)]
    fn resolution(vm: &mut VM<'_>) -> Value {
        allocate_micros(1, vm.heap)
    }
}
