//! Python `datetime.datetime` implementation.
//!
//! Monty stores datetimes with Jiff civil primitives and layers CPython-compatible
//! constructor rules, aware/naive comparison semantics, and arithmetic on top.

use std::{
    collections::hash_map::DefaultHasher,
    fmt::Write,
    hash::{Hash, Hasher},
};

use jiff::{
    SignedDuration,
    civil::{self, Date as CivilDate, DateTime as CivilDateTime, Time as CivilTime},
};
use monty_macros::pyattrs;
use monty_types::{
    DateTimeSource, MontyDateTime, MontyTimeZone, OsFunctionCall, ResourceTracker, SandboxTimeZone, local_wall_clock,
};

use crate::{
    args::{ArgValues, CInt, FromArgs, StrArg},
    bytecode::{CallResult, VM},
    comparison::RichCompareOp,
    defer_drop, defer_drop_mut,
    exception_private::{ExcType, ExcTypeExt, RunError, RunResult, SimpleException},
    hash::HashValue,
    heap::{
        ContainsHeap, DropGuard, DropWithContext, Heap, HeapData, HeapId, HeapItem, HeapObjectRead, HeapReadOutput,
        HeapReader,
    },
    intern::{Interns, StaticStrings},
    modules::time as time_module,
    py_attrs::PyAttrs,
    py_value::PyValue,
    types::{
        LazyHeapSet, PyTrait, TimeDelta, TimeZone, Type, TypeRef,
        date::{self, StrftimeArgs},
        str::{PyStr, StringRepr},
        time::{self, Time, TimeSpec},
        timedelta, timezone,
    },
    value::Value,
};

pub(crate) mod strptime;

/// Shared overflow wording for datetime conversions.
const DATE_OUT_OF_RANGE: &str = "date value out of range";

/// `datetime.datetime` storage backed by Jiff civil components plus an optional fixed offset.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub(crate) struct DateTime {
    naive: CivilDateTime,
    offset_seconds: Option<i32>,
    timezone_name: Option<String>,
    /// Stable timezone object identity for aware datetimes.
    ///
    /// CPython preserves the original `tzinfo` object identity (`dt.tzinfo is tz`)
    /// and repeated `dt.tzinfo` access returns the same object. We store a retained
    /// heap reference so attribute lookup can return a stable object instead of
    /// allocating a new timezone each time.
    tzinfo_ref: Option<HeapId>,
}

impl DateTime {
    /// The local calendar date, including for timezone-aware datetimes.
    pub(crate) fn date(&self) -> date::Date {
        date::Date(self.naive.date())
    }

    /// Returns the retained `tzinfo` heap reference, if this datetime is timezone-aware.
    ///
    /// Used by GC traversal (`collect_child_ids`) and ref-count cascade
    /// (`py_dec_ref_ids_for_data`) so that the timezone object stays alive as long
    /// as the datetime references it. Without this, `gc.collect` cannot reach the
    /// tzinfo and may sweep it while the datetime still points at the freed slot.
    pub(crate) fn tzinfo_ref(&self) -> Option<HeapId> {
        self.tzinfo_ref
    }

    /// The name of the attached time zone, if it has one.
    pub(crate) fn timezone_name(&self) -> Option<&str> {
        self.timezone_name.as_deref()
    }
}

impl Hash for DateTime {
    fn hash<H: Hasher>(&self, state: &mut H) {
        // Hash must be consistent with equality (py_eq).
        if is_aware(self) {
            // Aware datetimes compare equal if they represent the same UTC instant,
            // regardless of their local offset or timezone name.
            let _ = utc_micros(self).inspect(|m| m.hash(state));
        } else {
            // Naive datetimes compare equal if they have the same local fields.
            local_micros(self).hash(state);
        }
    }
}

/// Creates a datetime from civil components and optional fixed offset.
#[expect(clippy::too_many_arguments)]
pub(crate) fn from_components(
    year: i32,
    month: i32,
    day: i32,
    hour: i32,
    minute: i32,
    second: i32,
    microsecond: i32,
    tzinfo: Option<TimeZone>,
    tzinfo_ref: Option<HeapId>,
    heap: &mut HeapReader<'_>,
) -> RunResult<DateTime> {
    let naive = civil_datetime(year, month, day, hour, minute, second, microsecond, 0)?;
    datetime_with_zone(naive, tzinfo, tzinfo_ref, heap)
}

/// Validates the constructor's date and time fields in CPython's order.
#[expect(clippy::too_many_arguments)]
fn civil_datetime(
    year: i32,
    month: i32,
    day: i32,
    hour: i32,
    minute: i32,
    second: i32,
    microsecond: i32,
    fold: i32,
) -> RunResult<CivilDateTime> {
    let date_value = date::from_ymd(year, month, day)?;
    time::check_time_args(hour, minute, second, microsecond, fold)?;
    let time = CivilTime::new(
        i8::try_from(hour).expect("validated hour"),
        i8::try_from(minute).expect("validated minute"),
        i8::try_from(second).expect("validated second"),
        microsecond * 1_000,
    )
    .expect("validated time components");
    Ok(date_value.0.to_datetime(time))
}

/// Attaches the optional fixed-offset zone to a validated civil datetime.
fn datetime_with_zone(
    naive: CivilDateTime,
    tzinfo: Option<TimeZone>,
    tzinfo_ref: Option<HeapId>,
    heap: &mut HeapReader<'_>,
) -> RunResult<DateTime> {
    let (offset_seconds, timezone_name) = match tzinfo {
        Some(tz) => (Some(tz.offset_seconds), tz.name),
        None => (None, None),
    };
    if let Some(offset_seconds) = offset_seconds
        && !(-86_399..=86_399).contains(&offset_seconds)
    {
        return Err(SimpleException::new_msg(ExcType::ValueError, "timezone offset out of range").into());
    }

    let mut datetime = DateTime {
        naive,
        offset_seconds,
        timezone_name,
        tzinfo_ref: None,
    };

    attach_or_allocate_tzinfo_ref(&mut datetime, tzinfo_ref, heap);
    Ok(datetime)
}

/// Allocates a `datetime` parsed from text or a timestamp, aware with a fixed
/// offset when `offset_seconds` is given; `None` for a year outside Python's range.
#[expect(clippy::too_many_arguments)]
pub(crate) fn allocate_parsed(
    year: i32,
    month: i32,
    day: i32,
    hour: i32,
    minute: i32,
    second: i32,
    microsecond: i32,
    offset_seconds: Option<i32>,
    heap: &mut HeapReader<'_>,
) -> Option<Value> {
    let tzinfo = offset_seconds.map(|offset_seconds| TimeZone {
        offset_seconds,
        name: None,
    });
    // drop-lint: allow Result::ok RunError -- TODO: triage RunError discard
    let datetime = from_components(year, month, day, hour, minute, second, microsecond, tzinfo, None, heap).ok()?;
    Some(Value::allocate(datetime, heap))
}

/// Allocates a naive `datetime` from already-in-range components.
///
/// For the `datetime.min` / `datetime.max` class constants; anything derived
/// from user input must go through [`from_components`] to be validated.
/// The mutable [`HeapReader`] is required by that constructor's timezone handling.
#[expect(clippy::too_many_arguments)]
pub(crate) fn allocate_naive(
    year: i32,
    month: i32,
    day: i32,
    hour: i32,
    minute: i32,
    second: i32,
    microsecond: i32,
    heap: &mut HeapReader<'_>,
) -> Value {
    let datetime = from_components(year, month, day, hour, minute, second, microsecond, None, None, heap)
        .expect("caller guarantees in-range datetime components");
    Value::allocate(datetime, heap)
}

/// Returns true when this is an aware datetime.
#[must_use]
pub(crate) fn is_aware(datetime: &DateTime) -> bool {
    datetime.offset_seconds.is_some()
}

/// Returns the fixed offset seconds for aware datetimes.
#[must_use]
pub(crate) fn offset_seconds(datetime: &DateTime) -> Option<i32> {
    datetime.offset_seconds
}

/// Returns timezone metadata for aware datetimes.
#[must_use]
pub(crate) fn timezone_info(datetime: &DateTime) -> Option<TimeZone> {
    datetime.offset_seconds.map(|offset_seconds| TimeZone {
        offset_seconds,
        name: datetime.timezone_name.clone(),
    })
}

/// Returns civil components in compact integer widths for object conversion.
#[must_use]
pub(crate) fn to_components(datetime: &DateTime) -> Option<(i32, u8, u8, u8, u8, u8, u32)> {
    let year = i32::from(datetime.naive.year());
    if !year_in_python_range(year) {
        return None;
    }

    Some((
        year,
        u8::try_from(datetime.naive.date().month()).expect("month is always in 1..=12"),
        u8::try_from(datetime.naive.date().day()).expect("day is always in 1..=31"),
        u8::try_from(datetime.naive.time().hour()).expect("hour is always in 0..=23"),
        u8::try_from(datetime.naive.time().minute()).expect("minute is always in 0..=59"),
        u8::try_from(datetime.naive.time().second()).expect("second is always in 0..=59"),
        u32::try_from(datetime.naive.subsec_nanosecond() / 1_000).expect("positive microseconds"),
    ))
}

/// The host-value form of a datetime, or `None` when its year is outside 1..=9999.
#[must_use]
pub(crate) fn to_monty_datetime(datetime: &DateTime) -> Option<MontyDateTime> {
    let (year, month, day, hour, minute, second, microsecond) = to_components(datetime)?;
    Some(MontyDateTime {
        year,
        month,
        day,
        hour,
        minute,
        second,
        microsecond,
        offset_seconds: datetime.offset_seconds,
        timezone_name: datetime.timezone_name.clone(),
    })
}

/// Constructor for `datetime(...)`.
pub(crate) fn init(vm: &mut VM<'_>, args: ArgValues) -> RunResult<Value> {
    let DatetimeInitArgs {
        year,
        month,
        day,
        hour,
        minute,
        second,
        microsecond,
        tzinfo,
        fold,
    } = DatetimeInitArgs::from_args(args, vm)?;
    let fields = [year, month, day, hour, minute, second, microsecond, tzinfo, fold];
    defer_drop!(fields, vm);
    let [year, month, day, hour, minute, second, microsecond, tzinfo, fold] = fields;
    let year = date::c_int(year, vm)?;
    let month = date::c_int(month, vm)?;
    let day = date::c_int(day, vm)?;
    let hour = date::c_int(hour, vm)?;
    let minute = date::c_int(minute, vm)?;
    let second = date::c_int(second, vm)?;
    let microsecond = date::c_int(microsecond, vm)?;
    let fold = date::c_int(fold, vm)?;

    let naive = civil_datetime(year, month, day, hour, minute, second, microsecond, fold)?;
    let (tz, tz_ref) = tzinfo_from_value(tzinfo, vm.heap, vm.interns)?;
    let dt = datetime_with_zone(naive, tz, tz_ref, vm.heap)?;
    Ok(Value::allocate(dt, vm.heap))
}

/// Argument shape for `datetime(year, month, day, hour=0, minute=0, second=0,
/// microsecond=0, tzinfo=None, *, fold=0)`.
///
/// CPython emits two distinct wordings for over-arity: when the overflow
/// could still fit in the keyword-only tail (`actual <= 9`) the message is
/// "datetime() takes at most 8 *positional* arguments"; once it exceeds the
/// total slot count it switches to "datetime() takes at most 9 arguments".
/// The derive turns the pivot on automatically for `style = c_named` structs with
/// keyword-only fields — the trailing kw-only `fold` slot is what bumps
/// `max_total` to 9.
///
/// `fold` itself is accepted for CPython parity but currently has no effect
/// on the stored datetime — Monty does not track DST-fold disambiguation.
#[derive(FromArgs)]
#[from_args(name = "datetime", style = c_named)]
struct DatetimeInitArgs {
    year: Value,
    month: Value,
    day: Value,
    #[from_args(default = Value::Int(0))]
    hour: Value,
    #[from_args(default = Value::Int(0))]
    minute: Value,
    #[from_args(default = Value::Int(0))]
    second: Value,
    #[from_args(default = Value::Int(0))]
    microsecond: Value,
    #[from_args(default = Value::None)]
    tzinfo: Value,
    #[from_args(kw_only, default = Value::Int(0))]
    fold: Value,
}

/// Reads `datetime.now(tz=None)` from the session clock, preserving `tz` identity.
/// Naive results use the session zone. A `CallHost` clock yields `DateTimeNow`
/// with a validated [`Option<MontyTimeZone>`] for the host to answer.
pub(crate) fn class_now(vm: &mut VM<'_>, args: ArgValues) -> RunResult<CallResult> {
    let NowArgs { tz } = NowArgs::from_args(args, vm)?;
    defer_drop!(tz, vm);
    let (tz, tz_ref) = tzinfo_from_value(tz, vm.heap, vm.interns)?;
    // Invalid fixed instants raise; only CallHost falls back to the host's clock.
    let Some(utc) = sandbox_instant(vm)? else {
        let tz = tz.map(|tz| MontyTimeZone {
            offset_seconds: tz.offset_seconds,
            name: tz.name,
        });
        return Ok(CallResult::OsCall(OsFunctionCall::DateTimeNow(tz)));
    };
    let mut dt = match &tz {
        Some(tz) => from_utc_naive_with_timezone_parts(utc, tz.offset_seconds, tz.name.clone()),
        None => from_local_naive(sandbox_local_wall_clock(vm, utc)?),
    }
    .ok_or_else(date_out_of_range)?;
    attach_or_allocate_tzinfo_ref(&mut dt, tz_ref, vm.heap);
    Ok(CallResult::Value(Value::allocate(dt, vm.heap)))
}

/// Allocates a naive datetime within Python's year range.
pub(crate) fn naive_value(naive: CivilDateTime, vm: &mut VM<'_>) -> RunResult<Value> {
    let dt = from_local_naive(naive).ok_or_else(date_out_of_range)?;
    Ok(Value::allocate(dt, vm.heap))
}

/// Argument shape for `datetime.fromtimestamp(timestamp, tz=None)`, a
/// `PyArg_ParseTupleAndKeywords` parser: `at_most_total` gives CPython's
/// `fromtimestamp() takes at most 2 arguments (3 given)` for a duplicated `tz`.
#[derive(FromArgs)]
#[from_args(name = "fromtimestamp", style = c_named, at_most_total)]
struct FromtimestampArgs {
    timestamp: Value,
    #[from_args(default = Value::None)]
    tz: Value,
}

/// How a float `fromtimestamp()` argument is cut to the result's precision:
/// `datetime` rounds half-even to microseconds, `date` floors to whole seconds.
#[derive(Clone, Copy)]
pub(crate) enum TimestampRounding {
    HalfEven,
    Floor,
}

/// Resolves an instant's zone even when its UTC year lies outside the civil range.
/// Clamping only affects the rules lookup; wall-clock validation uses the full instant.
pub(crate) fn timestamp_zone(seconds: i64, micros: u32, zone: &SandboxTimeZone) -> MontyTimeZone {
    let utc = civil::date(1970, 1, 1)
        .at(0, 0, 0, 0)
        .checked_add(SignedDuration::new(
            seconds,
            i32::try_from(micros * 1_000).expect("subsecond nanoseconds"),
        ))
        .unwrap_or(if seconds < 0 {
            CivilDateTime::MIN
        } else {
            CivilDateTime::MAX
        });
    zone.at(utc)
}

/// Converts epoch seconds to wall time without requiring the UTC intermediate
/// to fit in Jiff's civil range (year 10000 can shift back into year 9999).
pub(crate) fn timestamp_wall_clock(seconds: i64, micros: u32, offset: i32) -> RunResult<CivilDateTime> {
    let shifted = SignedDuration::new(seconds, i32::try_from(micros * 1_000).expect("subsecond nanoseconds"))
        .checked_add(SignedDuration::from_secs(i64::from(offset)));
    let wall = shifted
        .and_then(|duration| civil::date(1970, 1, 1).at(0, 0, 0, 0).checked_add(duration).ok())
        .ok_or_else(|| beyond_civil_range(seconds.saturating_add(i64::from(offset))))?;
    if year_in_python_range(wall.year()) {
        Ok(wall)
    } else {
        Err(date::year_out_of_range(wall.year()))
    }
}

/// The error for a timestamp outside Jiff's civil range. CPython's `localtime()` still
/// holds the year while `year - 1900` fits a C `int`, so it raises the year error;
/// past that it raises `OSError`, which Monty words as the `time_t` overflow.
/// The zone offset is ignored: it can only move the year within hours of a new year.
#[cold]
fn beyond_civil_range(seconds: i64) -> RunError {
    let year = civil_year(seconds);
    if i32::try_from(year - 1900).is_ok() {
        date::year_out_of_range(year)
    } else {
        ExcType::timestamp_out_of_range()
    }
}

/// The proleptic Gregorian year of the instant `seconds` after the Unix epoch, for any
/// `i64` (Howard Hinnant's `civil_from_days`), including years outside Jiff's range.
fn civil_year(seconds: i64) -> i64 {
    date::civil_year_from_days(seconds.div_euclid(86_400))
}

/// Whole seconds and microseconds of a timestamp argument, as CPython's
/// `_PyTime_ObjectToTimeval` / `_PyTime_ObjectToTime_t` read it; shared with the
/// `time` module. `None` when the value has neither `__index__` nor `__float__`.
pub(crate) fn timestamp_parts(
    value: &Value,
    rounding: TimestampRounding,
    vm: &mut VM<'_>,
) -> RunResult<Option<(i64, u32)>> {
    match value.py_value(vm) {
        PyValue::Bool(b) => Ok(Some((i64::from(b), 0))),
        PyValue::Int(integer) => Ok(Some((
            integer.to_i64(vm).ok_or_else(ExcType::timestamp_out_of_range)?,
            0,
        ))),
        PyValue::Float(f) => split_float_timestamp(f, rounding).map(Some),
        _ => match value.py_index_impl_sync(vm)? {
            Some(index) => {
                defer_drop!(index, vm);
                timestamp_parts(index, rounding, vm)
            }
            None => value
                .py_float_impl(vm)?
                .map(|value| split_float_timestamp(value, rounding))
                .transpose(),
        },
    }
}

/// Splits a float timestamp into whole seconds and microseconds in `0..1_000_000`,
/// following CPython's `_PyTime_DoubleToDenominator` (half-even) or its
/// `_PyTime_ROUND_FLOOR` conversion to whole seconds.
// Both casts are range-checked: `whole` fits `i64` and `fraction` is a rounded value in `0..1_000_000`.
#[expect(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
fn split_float_timestamp(value: f64, rounding: TimestampRounding) -> RunResult<(i64, u32)> {
    if value.is_nan() {
        return Err(ExcType::invalid_nan());
    }
    let (mut whole, mut fraction) = match rounding {
        TimestampRounding::HalfEven => {
            let whole = value.trunc();
            (whole, ((value - whole) * 1_000_000.0).round_ties_even())
        }
        TimestampRounding::Floor => (value.floor(), 0.0),
    };
    if fraction >= 1_000_000.0 {
        fraction -= 1_000_000.0;
        whole += 1.0;
    } else if fraction < 0.0 {
        fraction += 1_000_000.0;
        whole -= 1.0;
    }
    // `time_t` is 64 bits on every supported platform; the comparison also rejects infinities.
    if !(-9_223_372_036_854_775_808.0..9_223_372_036_854_775_808.0).contains(&whole) {
        return Err(ExcType::timestamp_out_of_range());
    }
    Ok((whole as i64, fraction as u32))
}

/// The wall clock at `offset_seconds` from the UTC instant `utc`, raising CPython's
/// `year must be in 1..9999` when the result leaves `datetime`'s range.
pub(crate) fn wall_clock_at(utc: CivilDateTime, offset_seconds: i32) -> RunResult<CivilDateTime> {
    local_wall_clock(utc, offset_seconds).ok_or_else(|| {
        let seconds =
            i64::try_from(epoch_duration(utc).as_nanos().div_euclid(1_000_000_000)).expect("civil seconds fit i64");
        date::year_out_of_range(civil_year(seconds + i64::from(offset_seconds)))
    })
}

/// Elapsed time from the Unix epoch, without the narrower bounds of a Jiff timestamp.
pub(crate) fn epoch_duration(datetime: CivilDateTime) -> SignedDuration {
    datetime.duration_since(civil::date(1970, 1, 1).at(0, 0, 0, 0))
}

/// `datetime.astimezone(tz=None)`: the same instant in `tz`, or in the sandbox
/// zone at that instant when `tz` is `None`. A naive value is read as sandbox-local
/// wall time, as CPython reads it in the host's zone.
fn astimezone(dt: &DateTime, vm: &mut VM<'_>, args: ArgValues) -> RunResult<CallResult> {
    let AstimezoneArgs { tz } = AstimezoneArgs::from_args(args, vm)?;
    defer_drop!(tz, vm);
    let (tz, tz_ref) = tzinfo_from_value(tz, vm.heap, vm.interns)?;
    let zone = &vm.env.os_policy.timezone;
    // CPython forms `self - utcoffset()` as a datetime, so the UTC intermediate
    // must be in range as well as the result.
    let utc = if dt.offset_seconds.is_some() {
        to_utc_naive(dt).filter(|utc| year_in_python_range(utc.year()))
    } else {
        probe_neighbouring_days(dt.naive.date())?;
        zone.utc_from_local(dt.naive)
    }
    .ok_or_else(date_out_of_range)?;
    let target = match tz {
        Some(tz) => MontyTimeZone {
            offset_seconds: tz.offset_seconds,
            name: tz.name,
        },
        None => zone.at(utc),
    };
    let mut converted =
        from_utc_naive_with_timezone_parts(utc, target.offset_seconds, target.name).ok_or_else(date_out_of_range)?;
    attach_or_allocate_tzinfo_ref(&mut converted, tz_ref, vm.heap);
    Ok(CallResult::Value(Value::allocate(converted, vm.heap)))
}

/// CPython finds a naive value's local offset by rendering the days either side
/// of it, so the first and last representable days raise before any conversion
/// happens — in every zone, including UTC. Monty needs no such probe, but the
/// error is observable, so it is reproduced.
fn probe_neighbouring_days(date: CivilDate) -> RunResult<()> {
    if date == civil::date(1, 1, 1) {
        Err(date::year_out_of_range(0))
    } else if date == CivilDate::MAX {
        Err(date::year_out_of_range(10_000))
    } else {
        Ok(())
    }
}

/// Argument shape for `datetime.astimezone(tz=None)`, checked like [`NowArgs`]:
/// `at_most_total` gives CPython's `astimezone() takes at most 1 argument (2 given)`.
#[derive(FromArgs)]
#[from_args(name = "astimezone", at_most_total)]
struct AstimezoneArgs {
    #[from_args(default = Value::None)]
    tz: Value,
}

/// Reads the session clock in UTC; `None` means `CallHost` and requires suspension.
/// Unrepresentable fixed instants raise `OverflowError` for all three clock calls.
pub(crate) fn sandbox_instant(vm: &VM<'_>) -> RunResult<Option<CivilDateTime>> {
    match vm.env.os_policy.datetime {
        DateTimeSource::CallHost => Ok(None),
        source => source.read().map(Some).ok_or_else(date_out_of_range),
    }
}

/// Converts UTC to the session zone's wall clock for naive `now()` and `today()`;
/// out-of-range years raise `OverflowError`.
pub(crate) fn sandbox_local_wall_clock(vm: &VM<'_>, utc: CivilDateTime) -> RunResult<CivilDateTime> {
    let offset = vm.env.os_policy.timezone.at(utc).offset_seconds;
    local_wall_clock(utc, offset).ok_or_else(date_out_of_range)
}

fn date_out_of_range() -> RunError {
    SimpleException::new_msg(ExcType::OverflowError, DATE_OUT_OF_RANGE).into()
}

/// Argument shape for `datetime.now(tz=None)`.
///
/// `tz` stays a raw [`Value`] so the None-or-timezone check runs in the body
/// (`tzinfo_from_value`) with CPython's tzinfo wording. `at_most_total`
/// matches CPython's `PyArg_ParseTupleAndKeywords` pre-count: a duplicate tz
/// (`now(utc, tz=utc)`) reports "takes at most 1 argument (2 given)".
#[derive(FromArgs)]
#[from_args(name = "now", at_most_total)]
struct NowArgs {
    #[from_args(default = Value::None)]
    tz: Value,
}

/// Allocates the `datetime` `combine` returns, given its resolved parts.
fn combine_allocate(
    vm: &mut VM<'_>,
    (year, month, day): (i32, i32, i32),
    time: &Time,
    (tz, tz_ref): (Option<TimeZone>, Option<HeapId>),
) -> RunResult<Value> {
    let (hour, minute, second, microsecond) = time.components_i32();
    let combined = from_components(year, month, day, hour, minute, second, microsecond, tz, tz_ref, vm.heap)?;
    Ok(Value::allocate(combined, vm.heap))
}

/// Argument shape for `datetime.combine(date, time, tzinfo=self.tzinfo)`.
///
/// Every field stays a raw [`Value`] so the type checks run in the body with
/// CPython's own wording (`combine() argument 1 must be datetime.date, not
/// str`, and the shared `tzinfo argument must be ...` message).
#[derive(FromArgs)]
#[from_args(name = "combine", style = c_named, at_most_total)]
struct CombineArgs {
    date: Value,
    time: Value,
    // `Option<Value>` keeps "omitted" (inherit the time's zone) distinct from an
    // explicit `tzinfo=None` (make the result naive).
    #[from_args(default)]
    tzinfo: Option<Value>,
}

/// Extracts `(year, month, day)` from `combine`'s first argument.
fn combine_date_part(date: &Value, vm: &mut VM<'_>) -> RunResult<(i32, i32, i32)> {
    let naive = match date {
        Value::Ref(id) => match vm.heap.get(*id) {
            HeapData::Date(d) => Some(d.0),
            HeapData::DateTime(dt) => Some(dt.naive.date()),
            _ => None,
        },
        _ => None,
    };
    let naive = naive.ok_or_else(|| {
        ExcType::type_error_bad_arg_named(
            "combine",
            "date",
            "datetime.date",
            date.py_type_heap(vm.heap).cpython_arg_name(vm.heap, vm.interns),
        )
    })?;
    Ok((
        i32::from(naive.year()),
        i32::from(naive.month()),
        i32::from(naive.day()),
    ))
}

/// Extracts the `Time` from `combine`'s second argument.
///
/// The clone shares the original's `tzinfo_ref` without taking a reference to
/// it, so it is only safe while the caller's guard keeps the source `time`
/// alive.
fn combine_time_part(time: &Value, vm: &mut VM<'_>) -> RunResult<Time> {
    time.get_as::<Time>(vm.heap)
        .cloned()
        .ok_or_else(|| combine_bad_time_arg(time, vm))
}

/// Rejects a non-time argument to `datetime.combine`.
fn combine_bad_time_arg(time: &Value, vm: &VM<'_>) -> RunError {
    ExcType::type_error_bad_arg_named(
        "combine",
        "time",
        "datetime.time",
        time.py_type_heap(vm.heap).cpython_arg_name(vm.heap, vm.interns),
    )
}

/// Rewrites a datetime ISO string whose time hour is 24 so the existing parser can read it.
fn rewrite_datetime_hour_24(s: &str) -> Option<String> {
    let bytes = s.as_bytes();
    if bytes.len() <= 10 || !matches!(bytes[10], b'T' | b't' | b' ') {
        return None;
    }
    let rewritten_time = time::rewrite_iso_hour_24(&s[11..])?;
    let mut rewritten = String::with_capacity(s.len());
    rewritten.push_str(&s[..11]);
    rewritten.push_str(&rewritten_time);
    Some(rewritten)
}

/// Whether a parsed datetime sits on midnight, the only clock CPython accepts with hour 24.
fn is_midnight(dt: &DateTime) -> bool {
    dt.naive.hour() == 0 && dt.naive.minute() == 0 && dt.naive.second() == 0 && dt.naive.subsec_nanosecond() == 0
}

/// Moves a parsed hour-24 datetime to midnight of the next day.
fn roll_hour_24_to_next_day(dt: &mut DateTime) -> RunResult<()> {
    let next = dt
        .naive
        .date()
        .tomorrow()
        .map_err(|_| date::year_out_of_range(10_000))?;
    if !year_in_python_range(next.year()) {
        return Err(date::year_out_of_range(next.year()));
    }
    dt.naive = next.to_datetime(dt.naive.time());
    Ok(())
}

/// Releases the timezone reference a parsed datetime owns before it is allocated.
impl<C: ContainsHeap> DropWithContext<C> for DateTime {
    fn drop_with(self, heap: &mut C) {
        if let Some(tzinfo_ref) = self.tzinfo_ref {
            heap.dec_ref(tzinfo_ref);
        }
        // drop-lint: ignore drop types::datetime::DateTime -- timezone ref already released
    }
}

/// Parses an ISO 8601 datetime string into a `DateTime`.
///
/// Uses speedate's RFC 3339 parser for Python-compatible ISO 8601 parsing (the
/// same parser used by pydantic). Falls back to date-only parsing for bare
/// `YYYY-MM-DD` inputs.
fn parse_iso_datetime(s: &str, heap: &mut HeapReader<'_>) -> Option<DateTime> {
    let bytes = s.as_bytes();

    // Try full datetime first, then fall back to date-only (defaults to midnight)
    if let Ok(parsed) = speedate::DateTime::parse_bytes_rfc3339(bytes) {
        let d = &parsed.date;
        let t = &parsed.time;
        let tz = t.tz_offset.map(|offset_seconds| TimeZone {
            offset_seconds,
            name: None,
        });
        // drop-lint: allow Result::ok RunError -- TODO: triage RunError discard
        from_components(
            i32::from(d.year),
            i32::from(d.month),
            i32::from(d.day),
            i32::from(t.hour),
            i32::from(t.minute),
            i32::from(t.second),
            i32::try_from(t.microsecond).unwrap_or(0),
            tz,
            None,
            heap,
        )
        .ok()
    } else {
        // Date-only input: parse as date, default time to midnight
        let d = speedate::Date::parse_bytes(bytes).ok()?;
        // drop-lint: allow Result::ok RunError -- TODO: triage RunError discard
        from_components(
            i32::from(d.year),
            i32::from(d.month),
            i32::from(d.day),
            0,
            0,
            0,
            0,
            None,
            None,
            heap,
        )
        .ok()
    }
}

/// `datetime + timedelta`, raising CPython's `OverflowError` outside years 1 to 9999.
pub(crate) fn py_add(datetime: &DateTime, delta: &TimeDelta, heap: &mut HeapReader<'_>) -> RunResult<Value> {
    offset_datetime(datetime, timedelta::signed_duration(delta), heap)
}

/// `datetime - timedelta`, raising CPython's `OverflowError` outside years 1 to 9999.
pub(crate) fn py_sub_timedelta(datetime: &DateTime, delta: &TimeDelta, heap: &mut HeapReader<'_>) -> RunResult<Value> {
    // Negate the duration, not the Python timedelta, which overflows for timedelta.max.
    offset_datetime(datetime, -timedelta::signed_duration(delta), heap)
}

/// The datetime `delta` after `datetime`, or CPython's `OverflowError` outside years 1 to 9999.
fn offset_datetime(datetime: &DateTime, delta: SignedDuration, heap: &mut HeapReader<'_>) -> RunResult<Value> {
    // Anchor at the epoch: Jiff bounds a duration's day count as an epoch day,
    // which would otherwise reject a valid shift from year 1 to year 9999.
    let naive = epoch_duration(datetime.naive)
        .checked_add(delta)
        .and_then(|duration| civil::date(1970, 1, 1).at(0, 0, 0, 0).checked_add(duration).ok())
        .ok_or_else(date::date_value_out_of_range)?;
    if !year_in_python_range(naive.year()) {
        return Err(date::date_value_out_of_range());
    }
    let mut next = DateTime {
        naive,
        tzinfo_ref: None,
        ..datetime.clone()
    };
    attach_or_allocate_tzinfo_ref(&mut next, datetime.tzinfo_ref, heap);
    Ok(Value::allocate(next, heap))
    // drop-lint: ignore drop types::datetime::DateTime -- TODO: triage
}

/// `datetime - datetime` returns a timedelta with the difference.
///
/// Both datetimes must be either aware or naive; mixing returns `None`.
pub(crate) fn py_sub_datetime(a: &DateTime, b: &DateTime, heap: &mut HeapReader<'_>) -> Option<Value> {
    if is_aware(a) != is_aware(b) {
        return None;
    }

    let diff = i128::from(utc_micros(a)?) - i128::from(utc_micros(b)?);
    // drop-lint: allow Result::ok RunError -- TODO: triage
    let delta = timedelta::from_total_microseconds(diff).ok()?;
    Some(Value::allocate(delta, heap))
}

/// Validates a `tzinfo` argument and extracts its timezone data plus heap identity.
///
/// Returns `(None, None)` for `None` and `(Some(tz), Some(id))` for a `timezone`
/// instance — the two are always both present or both absent, which is what lets
/// callers keep "aware implies an attached tzinfo object" as an invariant. Any
/// other type is rejected with CPython's wording. Shared with [`time`] so both
/// constructors accept exactly the same tzinfo surface.
///
/// [`time`]: crate::types::time
pub(crate) fn tzinfo_from_value(
    value: &Value,
    heap: &Heap,
    interns: &Interns,
) -> RunResult<(Option<TimeZone>, Option<HeapId>)> {
    match value {
        Value::None => Ok((None, None)),
        Value::Ref(id) => match heap.get(*id) {
            HeapData::TimeZone(tz) => Ok((Some(tz.clone()), Some(*id))),
            other => Err(ExcType::type_error_tzinfo(&other.py_type().name(heap, interns))),
        },
        _ => Err(ExcType::type_error_tzinfo(value.py_type_shallow().name())),
    }
}

/// Attaches a stable tzinfo identity to aware datetimes.
///
/// If `preferred_tzinfo_ref` is provided, it is retained and reused so identity
/// semantics (`is`) match the input timezone object. Otherwise we allocate (or
/// canonicalize to the UTC singleton) a timezone object once and reuse it.
fn attach_or_allocate_tzinfo_ref(
    datetime: &mut DateTime,
    preferred_tzinfo_ref: Option<HeapId>,
    heap: &mut HeapReader<'_>,
) {
    let Some(offset_seconds) = datetime.offset_seconds else {
        datetime.tzinfo_ref = None;
        return;
    };

    let tzinfo_ref = if let Some(tzinfo_ref) = preferred_tzinfo_ref {
        heap.inc_ref(tzinfo_ref);
        tzinfo_ref
    } else {
        allocate_tzinfo_ref(offset_seconds, datetime.timezone_name.clone(), heap)
    };
    datetime.tzinfo_ref = Some(tzinfo_ref);
}

/// Allocates a timezone object for datetime storage, canonicalizing UTC to the
/// shared singleton object.
///
/// Returns an *owned* reference, so the caller must hand it to a field that
/// releases it (`DateTime::tzinfo_ref`, `Time::tzinfo_ref`).
pub(crate) fn allocate_tzinfo_ref(
    offset_seconds: i32,
    timezone_name: Option<String>,
    heap: &mut HeapReader<'_>,
) -> HeapId {
    if offset_seconds == 0 && timezone_name.is_none() {
        let utc = heap.get_timezone_utc();
        defer_drop!(utc, heap);
        let Value::Ref(id) = utc else {
            unreachable!("timezone.utc must be heap-allocated");
        };
        heap.inc_ref(*id);
        return *id;
    }
    let tz = TimeZone {
        offset_seconds,
        name: timezone_name,
    };
    heap.allocate(HeapData::TimeZone(tz))
}

/// Returns local wall-clock microseconds since Unix epoch for the datetime.
#[must_use]
pub(crate) fn local_micros(datetime: &DateTime) -> Option<i64> {
    if !year_in_python_range(datetime.naive.date().year()) {
        return None;
    }
    i64::try_from(epoch_duration(datetime.naive).as_micros()).ok()
}

/// Returns UTC microseconds since Unix epoch for aware datetimes, otherwise local micros.
#[must_use]
pub(crate) fn utc_micros(datetime: &DateTime) -> Option<i64> {
    let local = local_micros(datetime)?;
    Some(local - i64::from(datetime.offset_seconds.unwrap_or(0)) * 1_000_000)
}

/// Constructs a naive datetime only when its year is in Python's range.
fn from_local_naive(naive: CivilDateTime) -> Option<DateTime> {
    if !year_in_python_range(naive.date().year()) {
        return None;
    }
    Some(DateTime {
        naive,
        offset_seconds: None,
        timezone_name: None,
        tzinfo_ref: None,
    })
}

/// Constructs an aware datetime in a fixed offset, bounding its local year.
fn from_utc_naive_with_timezone_parts(
    utc_naive: CivilDateTime,
    offset_seconds: i32,
    timezone_name: Option<String>,
) -> Option<DateTime> {
    if !(-86_399..=86_399).contains(&offset_seconds) {
        return None;
    }
    let offset_delta = SignedDuration::from_secs(i64::from(offset_seconds));
    let local = utc_naive.checked_add(offset_delta).ok()?;
    if !year_in_python_range(local.date().year()) {
        return None;
    }
    Some(DateTime {
        naive: local,
        offset_seconds: Some(offset_seconds),
        timezone_name,
        tzinfo_ref: None,
    })
}

/// UTC civil components for aware conversions, or `None` outside Jiff's range.
fn to_utc_naive(datetime: &DateTime) -> Option<CivilDateTime> {
    let offset_seconds = datetime.offset_seconds?;
    let offset_delta = SignedDuration::from_secs(i64::from(offset_seconds));
    datetime.naive.checked_sub(offset_delta).ok()
}

#[must_use]
fn year_in_python_range(year: impl Into<i32>) -> bool {
    (1..=9999).contains(&year.into())
}

/// Formats a [`DateTime`] with a `strftime` directive string, shared by the
/// `datetime.strftime()` method and f-string formatting (`f"{dt:%Y-%m-%d}"`).
///
/// Unknown directives pass through as on glibc/Linux CPython.
/// Zone directives come from the stored offset and name, or are empty when naive.
pub(crate) fn format_datetime_strftime(dt: &DateTime, format: &str, tracker: &ResourceTracker) -> RunResult<String> {
    let format = date::rewrite_zone_directives(format, dt.offset_seconds, dt.timezone_name.as_deref(), tracker)?;
    date::render_strftime(dt.naive, &format, tracker)
}

/// Formats a datetime as an ISO 8601 string with the given separator, at the
/// clock precision `spec` asks for.
///
/// Matches CPython's `datetime.isoformat(sep='T', timespec='auto')`.
fn format_isoformat(dt: &DateTime, sep: char, spec: TimeSpec) -> String {
    let Some((year, month, day, hour, minute, second, microsecond)) = to_components(dt) else {
        return "<out of range>".to_owned();
    };
    let mut s = format!("{year:04}-{month:02}-{day:02}{sep}");
    spec.write_clock(
        &mut s,
        u32::from(hour),
        u32::from(minute),
        u32::from(second),
        microsecond,
    );
    if let Some(offset) = offset_seconds(dt) {
        s.push_str(&timezone::format_offset_hms(offset));
    }
    s
}

/// Argument shape for `datetime.isoformat(sep='T', timespec='auto')`.
///
/// `sep` stays a raw [`Value`] because CPython's `C` converter has wording no
/// `FromValue` impl produces — it reports the *length* of a rejected string
/// (`not a string of length 2`) — so [`isoformat_separator`] checks it in the
/// body.
#[derive(FromArgs)]
#[from_args(name = "isoformat", style = c_named, at_most_total, bad_arg_named)]
struct IsoformatArgs {
    #[from_args(default)]
    sep: Option<Value>,
    #[from_args(default)]
    timespec: Option<StrArg>,
}

/// Validates `isoformat`'s `sep` argument: any single character, `'T'` by default.
///
/// CPython takes it through the `C` format unit, which accepts one character
/// (not one byte — `dt.isoformat('日')` is fine) and rejects everything else
/// with the argument's length rather than its type.
fn isoformat_separator(sep: Option<&Value>, vm: &VM<'_>) -> RunResult<char> {
    let Some(sep) = sep else { return Ok('T') };
    // `try_as_str_heap`'s own message is the generic `expected string, not X`, so
    // only its success is used and the rejection is reworded here.
    // drop-lint: allow Result::ok RunError -- TODO: triage
    match sep.try_as_str_heap(vm.heap, vm.interns).ok() {
        Some(s) if s.chars().count() == 1 => Ok(s.chars().next().expect("just counted one char")),
        Some(s) => Err(ExcType::type_error(format!(
            "isoformat(): argument 'sep' must be a unicode character, not a string of length {}",
            s.chars().count()
        ))),
        None => Err(ExcType::type_error_bad_arg_named(
            "isoformat",
            "sep",
            "a unicode character",
            sep.py_type_heap(vm.heap).cpython_arg_name(vm.heap, vm.interns),
        )),
    }
}

/// `datetime.timestamp()`: seconds since the Unix epoch. An aware value converts
/// through its own offset; a naive one is read as session-local wall time, as
/// CPython reads it in the host's zone, at its first occurrence in a DST fold.
fn compute_timestamp(dt: &DateTime, zone: &SandboxTimeZone, tracker: &ResourceTracker) -> RunResult<f64> {
    if let Some(offset) = dt.offset_seconds {
        // CPython uses timedelta.total_seconds() for aware datetimes. Adding the fraction
        // separately loses precision just before the epoch, when the two terms nearly cancel.
        let micros = epoch_duration(dt.naive).as_micros() - i128::from(offset) * timedelta::MICROSECONDS_PER_SECOND;
        return timedelta::microsecond_ratio(micros, timedelta::MICROSECONDS_PER_SECOND, tracker);
    }
    probe_local_offset(dt.naive, zone)?;
    let offset = zone.offset_for_local(dt.naive).ok_or_else(date_out_of_range)?;
    // Seconds, not a datetime: the instant may fall outside the range a `datetime`
    // holds at either end of it, and CPython still returns the number.
    let nanos = epoch_duration(dt.naive).as_nanos();
    let seconds = i64::try_from(nanos.div_euclid(1_000_000_000)).expect("civil seconds fit i64") - i64::from(offset);
    let micros = u32::try_from(nanos.rem_euclid(1_000_000_000) / 1_000).expect("subsecond microseconds");
    Ok(seconds as f64 + f64::from(micros) / 1_000_000.0)
}

/// CPython solves a naive value's instant by rendering two candidates as civil
/// datetimes: the value shifted by the zone's offset, and the day before it.
/// Either can leave `datetime`'s range at the ends of it, where CPython's own
/// error escapes, so it is reproduced. Unlike [`probe_neighbouring_days`] this
/// depends on the offset: at the last representable day only a zone east of UTC
/// shifts past the end.
fn probe_local_offset(naive: CivilDateTime, zone: &SandboxTimeZone) -> RunResult<()> {
    let offset = zone.at(naive).offset_seconds;
    let shifted = wall_clock_at(naive, offset);
    if naive.date() == civil::date(1, 1, 1) {
        Err(date::year_out_of_range(0))
    } else {
        // drop-lint: ignore call std::result::Result<jiff::civil::DateTime, exception_private::RunError> --
        // TODO: triage
        shifted.map(|_| ())
    }
    // drop-lint: ignore drop std::result::Result<jiff::civil::DateTime, exception_private::RunError> -- TODO: triage
}

impl HeapItem for DateTime {
    fn py_dec_ref_ids(&mut self, stack: &mut Vec<HeapId>) {
        if let Some(tzinfo_ref) = self.tzinfo_ref {
            stack.push(tzinfo_ref);
        }
    }
}

/// `HeapRead`-based dispatch for `DateTime`, enabling the `HeapReadOutput` enum to
/// delegate `PyTrait` calls to heap-resident datetimes.
impl<'h> PyTrait<'h> for HeapObjectRead<'h, DateTime> {
    fn py_type(&self, _vm: &VM<'h>) -> TypeRef {
        Type::DateTime.into()
    }

    fn py_eq_impl(&self, other: &Value, vm: &mut VM<'h>) -> RunResult<Option<bool>> {
        let Some(other) = other.read_as::<DateTime>(vm.heap) else {
            return Ok(None);
        };
        let a = self.get(vm.heap);
        let b = other.get(vm.heap);
        Ok(Some(if is_aware(a) != is_aware(b) {
            false
        } else if is_aware(a) {
            utc_micros(a) == utc_micros(b)
        } else {
            local_micros(a) == local_micros(b)
        }))
    }

    fn py_hash(&self, vm: &mut VM<'h>) -> RunResult<Option<HashValue>> {
        let mut hasher = DefaultHasher::new();
        self.get(vm.heap).hash(&mut hasher);
        Ok(Some(HashValue::new(hasher.finish())))
    }

    fn py_richcompare_impl(&self, other: &Value, op: RichCompareOp, vm: &mut VM<'h>) -> RunResult<Value> {
        if op.is_equality() {
            return Ok(op.equality_result(self.py_eq_impl(other, vm)?));
        }
        let Some(HeapReadOutput::DateTime(other)) = other.read_heap(vm) else {
            return Ok(Value::NotImplemented);
        };
        let a = self.get(vm.heap);
        let b = other.get(vm.heap);
        if is_aware(a) != is_aware(b) {
            Err(ExcType::type_error(
                "can't compare offset-naive and offset-aware datetimes",
            ))
        } else if is_aware(a) {
            Ok(op.apply(Some(utc_micros(a).cmp(&utc_micros(b)))))
        } else {
            Ok(op.apply(Some(local_micros(a).cmp(&local_micros(b)))))
        }
    }

    fn py_repr_fmt(&self, f: &mut impl Write, vm: &mut VM<'h>, _heap_ids: &mut LazyHeapSet) -> RunResult<()> {
        let dt = self.get(vm.heap);
        let Some((year, month, day, hour, minute, second, microsecond)) = to_components(dt) else {
            f.write_str("datetime.datetime(<out of range>)")?;
            return Ok(());
        };

        write!(f, "datetime.datetime({year}, {month}, {day}, {hour}, {minute}")?;
        if second != 0 || microsecond != 0 {
            write!(f, ", {second}")?;
        }
        if microsecond != 0 {
            write!(f, ", {microsecond}")?;
        }
        if let Some(tzinfo) = timezone_info(dt) {
            if tzinfo.offset_seconds == 0 && tzinfo.name.is_none() {
                f.write_str(", tzinfo=datetime.timezone.utc")?;
            } else {
                let timedelta_repr = timezone::format_offset_timedelta_repr(tzinfo.offset_seconds);
                write!(f, ", tzinfo=datetime.timezone({timedelta_repr}")?;
                if let Some(name) = &tzinfo.name {
                    write!(f, ", {}", StringRepr(name))?;
                }
                f.write_char(')')?;
            }
        }
        f.write_char(')')?;
        Ok(())
    }

    fn py_str(&self, vm: &mut VM<'h>) -> RunResult<Value> {
        let dt = self.get(vm.heap);
        let Some((year, month, day, hour, minute, second, microsecond)) = to_components(dt) else {
            return Ok(Value::from_str("<out of range>", vm.heap));
        };
        let mut s = format!("{year:04}-{month:02}-{day:02} {hour:02}:{minute:02}:{second:02}");
        if microsecond != 0 {
            write!(s, ".{microsecond:06}").expect("writing to String cannot fail");
        }
        if let Some(offset) = offset_seconds(dt) {
            s.push_str(&timezone::format_offset_hms(offset));
        }
        Ok(Value::from_str(s, vm.heap))
    }

    fn py_add_impl(&self, other: &Value, vm: &mut VM<'h>) -> RunResult<Option<Value>> {
        let Some(other) = other.read_as::<TimeDelta>(vm.heap) else {
            return Ok(None);
        };
        let value = self.get(vm.heap).clone();
        let other = *other.get(vm.heap);
        py_add(&value, &other, vm.heap).map(Some)
    }

    fn py_sub_impl(&self, other: &Value, vm: &mut VM<'h>) -> RunResult<Option<Value>> {
        match other.read_heap(vm) {
            Some(HeapReadOutput::DateTime(other)) => {
                let value = self.get(vm.heap).clone();
                let other = other.get(vm.heap).clone();
                Ok(py_sub_datetime(&value, &other, vm.heap))
            }
            Some(HeapReadOutput::TimeDelta(other)) => {
                let value = self.get(vm.heap).clone();
                let other = *other.get(vm.heap);
                py_sub_timedelta(&value, &other, vm.heap).map(Some)
            }
            _ => Ok(None),
        }
    }

    fn py_getattr(&self, attr: &PyStr<'h>, vm: &mut VM<'h>) -> RunResult<Option<CallResult>> {
        // Read only the field being asked for: cloning the whole `DateTime` would
        // copy the timezone name's `String` on every `dt.year`.
        let int_attr = |value: i64| Ok(Some(CallResult::Value(Value::Int(value))));
        match attr.static_string(vm) {
            Some(StaticStrings::Year) => Ok(Some(CallResult::Value(Value::Int(i64::from(
                self.get(vm.heap).naive.date().year(),
            ))))),
            Some(StaticStrings::Month) => int_attr(i64::from(self.get(vm.heap).naive.month())),
            Some(StaticStrings::Day) => int_attr(i64::from(self.get(vm.heap).naive.day())),
            Some(StaticStrings::Hour) => int_attr(i64::from(self.get(vm.heap).naive.hour())),
            Some(StaticStrings::Minute) => int_attr(i64::from(self.get(vm.heap).naive.minute())),
            Some(StaticStrings::Second) => int_attr(i64::from(self.get(vm.heap).naive.second())),
            Some(StaticStrings::Microsecond) => {
                int_attr(i64::from(self.get(vm.heap).naive.subsec_nanosecond() / 1_000))
            }
            Some(StaticStrings::Tzinfo) => Ok(Some(CallResult::Value(self.tzinfo_value(vm)))),
            _ => Ok(None),
        }
    }
}

/// Datetime behaviour that needs both the object and the VM, so it cannot be
/// expressed as a plain function over [`DateTime`].
impl<'h> HeapObjectRead<'h, DateTime> {
    /// The `tzinfo` of a datetime as an owned value, or `Value::None` if it is naive.
    ///
    /// Prefers the retained object so `dt.tzinfo is tz` holds and repeated access
    /// returns one object. A datetime that has an offset but no retained reference —
    /// `tzinfo_ref` is absent from dumps written before it existed — rebuilds an equal
    /// `timezone` instead of reporting itself naive.
    fn tzinfo_value(&self, vm: &mut VM<'h>) -> Value {
        // Copy the inputs before `get_timezone_utc` mutably borrows the reader.
        let dt = self.get(vm.heap);
        let retained = dt.tzinfo_ref;
        let rebuilt = retained.is_none().then(|| timezone_info(dt)).flatten();

        if let Some(tzinfo_ref) = retained {
            vm.heap.inc_ref(tzinfo_ref);
            Value::Ref(tzinfo_ref)
        } else {
            match rebuilt {
                Some(tz) if tz.offset_seconds == 0 && tz.name.is_none() => vm.heap.get_timezone_utc(),
                Some(tz) => Value::allocate(tz, vm.heap),
                None => Value::None,
            }
        }
    }

    /// `datetime.replace(...)` — a copy with the named components substituted.
    ///
    /// Every field the caller omits is carried over, the `tzinfo` object identity
    /// included. Components are validated by [`from_components`], exactly as the
    /// constructor validates them.
    fn replace(&self, vm: &mut VM<'h>, args: ArgValues) -> RunResult<Value> {
        // `CivilDateTime` is `Copy` and the zone is taken by value, so the heap
        // borrow ends before `from_args` needs `&mut VM`. The carried-over
        // `tzinfo_ref` is borrowed, kept valid by this read handle until
        // `from_components` takes its own reference.
        let dt = self.get(vm.heap);
        let naive = dt.naive;
        let (current_tz, current_tz_ref) = (timezone_info(dt), dt.tzinfo_ref);

        let DatetimeReplaceArgs {
            year,
            month,
            day,
            hour,
            minute,
            second,
            microsecond,
            tzinfo,
            fold,
        } = DatetimeReplaceArgs::from_args(args, vm)?;

        // `tzinfo` is `Some(v)` only when the caller passed it; absent → preserve
        // existing tzinfo. The guard has to span `datetime_with_zone`, which is where
        // the new datetime takes its own reference: an argument built in the call,
        // `replace(tzinfo=timezone(...))`, has no other holder until then.
        defer_drop_mut!(tzinfo, vm);
        let new_naive = civil_datetime(
            year.map_or_else(|| i32::from(naive.date().year()), |CInt(new)| new),
            month.map_or_else(|| i32::from(naive.month()), |CInt(new)| new),
            day.map_or_else(|| i32::from(naive.day()), |CInt(new)| new),
            hour.map_or_else(|| i32::from(naive.hour()), |CInt(new)| new),
            minute.map_or_else(|| i32::from(naive.minute()), |CInt(new)| new),
            second.map_or_else(|| i32::from(naive.second()), |CInt(new)| new),
            microsecond.map_or_else(|| naive.subsec_nanosecond() / 1_000, |CInt(new)| new),
            fold.map_or(0, |CInt(new)| new),
        )?;
        let (new_tz, new_tz_ref) = match &*tzinfo {
            None => (current_tz, current_tz_ref),
            Some(tzinfo_value) => tzinfo_from_value(tzinfo_value, vm.heap, vm.interns)?,
        };

        let new_dt = datetime_with_zone(new_naive, new_tz, new_tz_ref, vm.heap)?;
        Ok(Value::allocate(new_dt, vm.heap))
    }
}

/// Optional positional-or-keyword arguments for `datetime.replace()`.
///
/// Absent fields inherit the existing datetime component via `map_or_else` at
/// the call site. `tzinfo` uses `Option<Value>` to distinguish an omitted
/// argument (preserve existing) from `None` (clear). `fold` is keyword-only and
/// validated (0 or 1) for CPython parity, though Monty does not store it.
#[derive(FromArgs)]
#[from_args(name = "replace", style = c_named, at_most_total)]
struct DatetimeReplaceArgs {
    #[from_args(default)]
    year: Option<CInt>,
    #[from_args(default)]
    month: Option<CInt>,
    #[from_args(default)]
    day: Option<CInt>,
    #[from_args(default)]
    hour: Option<CInt>,
    #[from_args(default)]
    minute: Option<CInt>,
    #[from_args(default)]
    second: Option<CInt>,
    #[from_args(default)]
    microsecond: Option<CInt>,
    #[from_args(default)]
    tzinfo: Option<Value>,
    #[from_args(kw_only, default)]
    fold: Option<CInt>,
}

pub(crate) struct PyDateTimeImpl;

#[pyattrs]
impl<'heap> PyAttrs<'heap> for PyDateTimeImpl {
    type Receiver = HeapObjectRead<'heap, DateTime>;

    #[pymethod(Isoformat)]
    fn isoformat<'h>(this: &mut HeapObjectRead<'h, DateTime>, args: ArgValues, vm: &mut VM<'h>) -> RunResult<Value> {
        let IsoformatArgs { sep, timespec } = IsoformatArgs::from_args(args, vm)?;
        defer_drop!(sep, vm);
        defer_drop!(timespec, vm);
        let separator = isoformat_separator(sep.as_ref(), vm)?;
        let spec = match timespec {
            Some(timespec) => TimeSpec::parse(timespec.as_str(vm))?,
            None => TimeSpec::Auto,
        };
        let dt = this.get(vm.heap);
        let s = format_isoformat(dt, separator, spec);
        Ok(Value::from_str(s, vm.heap))
    }

    pub(crate) fn strftime<'h>(
        this: &mut HeapObjectRead<'h, DateTime>,
        args: ArgValues,
        vm: &mut VM<'h>,
    ) -> RunResult<Value> {
        let StrftimeArgs { format } = StrftimeArgs::from_args(args, vm)?;
        defer_drop!(format, vm);
        let dt = this.get(vm.heap);
        let formatted = format_datetime_strftime(dt, format.as_str(vm), vm.heap.tracker())?;
        Ok(Value::from_str(formatted, vm.heap))
    }

    #[pymethod(Ctime)]
    fn ctime<'h>(this: &mut HeapObjectRead<'h, DateTime>, args: ArgValues, vm: &mut VM<'h>) -> RunResult<Value> {
        args.check_zero_args("datetime.ctime", vm.heap)?;
        Ok(Value::from_str(date::format_ctime(this.get(vm.heap).naive), vm.heap))
    }

    #[pymethod(Replace)]
    fn replace<'h>(this: &mut HeapObjectRead<'h, DateTime>, args: ArgValues, vm: &mut VM<'h>) -> RunResult<Value> {
        this.replace(vm, args)
    }

    #[pymethod(Date)]
    fn date<'h>(this: &mut HeapObjectRead<'h, DateTime>, args: ArgValues, vm: &mut VM<'h>) -> RunResult<Value> {
        args.check_zero_args("datetime.date", vm.heap)?;
        let date = this.get(vm.heap).date();
        Ok(Value::allocate(date, vm.heap))
    }

    #[pymethod(Time)]
    fn time<'h>(this: &mut HeapObjectRead<'h, DateTime>, args: ArgValues, vm: &mut VM<'h>) -> RunResult<Value> {
        Self::time_value(this, args, vm, false)
    }

    #[pymethod(Timetz)]
    fn timetz<'h>(this: &mut HeapObjectRead<'h, DateTime>, args: ArgValues, vm: &mut VM<'h>) -> RunResult<Value> {
        Self::time_value(this, args, vm, true)
    }

    #[pymethod(Timestamp)]
    fn timestamp<'h>(this: &mut HeapObjectRead<'h, DateTime>, args: ArgValues, vm: &mut VM<'h>) -> RunResult<Value> {
        args.check_zero_args("datetime.timestamp", vm.heap)?;
        let dt = this.get(vm.heap);
        let ts = compute_timestamp(dt, &vm.env.os_policy.timezone, vm.heap.tracker())?;
        Ok(Value::Float(ts))
    }

    #[pymethod(Astimezone)]
    fn astimezone<'h>(
        this: &mut HeapObjectRead<'h, DateTime>,
        args: ArgValues,
        vm: &mut VM<'h>,
    ) -> RunResult<CallResult> {
        let dt = this.get(vm.heap).clone();
        astimezone(&dt, vm, args)
    }

    #[pymethod(Utcoffset)]
    fn utcoffset<'h>(this: &mut HeapObjectRead<'h, DateTime>, args: ArgValues, vm: &mut VM<'h>) -> RunResult<Value> {
        args.check_zero_args("datetime.utcoffset", vm.heap)?;
        let dt = this.get(vm.heap);
        Ok(timezone::utcoffset_value(dt.offset_seconds, vm.heap))
    }

    #[pymethod(Tzname)]
    fn tzname<'h>(this: &mut HeapObjectRead<'h, DateTime>, args: ArgValues, vm: &mut VM<'h>) -> RunResult<Value> {
        args.check_zero_args("datetime.tzname", vm.heap)?;
        let dt = this.get(vm.heap);
        let Some(offset_seconds) = dt.offset_seconds else {
            return Ok(Value::None);
        };
        let name = timezone::tzname_string(offset_seconds, dt.timezone_name.as_deref());
        Ok(Value::from_str(name, vm.heap))
    }

    #[pymethod(Dst)]
    fn dst<'h>(_receiver: &mut HeapObjectRead<'h, DateTime>, args: ArgValues, vm: &mut VM<'h>) -> RunResult<Value> {
        args.check_zero_args("datetime.dst", vm.heap)?;
        // Only fixed-offset zones exist, and none of them observes DST.
        Ok(Value::None)
    }

    #[pymethod(Timetuple)]
    fn timetuple<'h>(this: &mut HeapObjectRead<'h, DateTime>, args: ArgValues, vm: &mut VM<'h>) -> RunResult<Value> {
        args.check_zero_args("datetime.timetuple", vm.heap)?;
        // `dst()` is always `None`, so `tm_isdst` is -1 for aware datetimes too.
        let wall = this.get(vm.heap).naive;
        Ok(time_module::naive_struct_time(wall, vm))
    }

    /// Builds time()/timetz() from copied civil components; only timetz retains tzinfo.
    fn time_value<'h>(
        this: &HeapObjectRead<'h, DateTime>,
        args: ArgValues,
        vm: &mut VM<'h>,
        keep_tz: bool,
    ) -> RunResult<Value> {
        let datetime = this.get(vm.heap).naive;
        // `time()` drops the timezone, `timetz()` keeps it — the only
        // difference between the two in CPython.
        args.check_zero_args(if keep_tz { "datetime.timetz" } else { "datetime.time" }, vm.heap)?;
        // Owned, so it must be released whether or not the time attaches it.
        let tzinfo = if keep_tz { this.tzinfo_value(vm) } else { Value::None };
        defer_drop!(tzinfo, vm);
        let naive = datetime.time();
        let micros = datetime.subsec_nanosecond() / 1_000;
        time::allocate(
            vm,
            i32::from(naive.hour()),
            i32::from(naive.minute()),
            i32::from(naive.second()),
            micros,
            // `DateTime` does not store `fold`, so the time is always unfolded.
            0,
            tzinfo,
        )
    }

    #[pyvalue(Min)]
    fn min(vm: &mut VM<'_>) -> Value {
        allocate_naive(1, 1, 1, 0, 0, 0, 0, vm.heap)
    }

    #[pyvalue(Max)]
    fn max(vm: &mut VM<'_>) -> Value {
        allocate_naive(9999, 12, 31, 23, 59, 59, 999_999, vm.heap)
    }

    #[pyvalue(Resolution)]
    fn resolution(vm: &mut VM<'_>) -> Value {
        timedelta::allocate_micros(1, vm.heap)
    }

    #[pyclassmethod(Fromordinal)]
    fn fromordinal(_: StaticStrings, _: TypeRef, args: ArgValues, vm: &mut VM<'_>) -> RunResult<CallResult> {
        let ordinal = date::ordinal(args, "datetime.fromordinal", vm)?;
        let date = date::date_from_ordinal(ordinal)?;
        let naive = date.0.at(0, 0, 0, 0);
        let dt = DateTime {
            naive,
            offset_seconds: None,
            timezone_name: None,
            tzinfo_ref: None,
        };
        Ok(CallResult::Value(Value::allocate(dt, vm.heap)))
    }

    #[pyclassmethod(Fromtimestamp)]
    fn fromtimestamp(_name: StaticStrings, _class: TypeRef, args: ArgValues, vm: &mut VM<'_>) -> RunResult<CallResult> {
        let FromtimestampArgs { timestamp, tz } = FromtimestampArgs::from_args(args, vm)?;
        defer_drop!(timestamp, vm);
        defer_drop!(tz, vm);
        let (tz, tz_ref) = tzinfo_from_value(tz, vm.heap, vm.interns)?;
        let (seconds, micros) = timestamp_parts(timestamp, TimestampRounding::HalfEven, vm)?
            .ok_or_else(|| ExcType::type_error_not_real_number(&timestamp.py_type_name(vm)))?;
        let mut dt = if let Some(tz) = tz {
            // CPython builds the UTC value first, so its year error comes first, and a
            // shifted result that leaves the range is `fromutc()`'s overflow.
            if !(1..=9999).contains(&civil_year(seconds)) {
                return Err(beyond_civil_range(seconds));
            }
            DateTime {
                // drop-lint: ignore drop RunError -- TODO: triage
                naive: timestamp_wall_clock(seconds, micros, tz.offset_seconds).map_err(|_| date_out_of_range())?,
                offset_seconds: Some(tz.offset_seconds),
                timezone_name: tz.name,
                tzinfo_ref: None,
            }
        } else {
            let offset = timestamp_zone(seconds, micros, &vm.env.os_policy.timezone).offset_seconds;
            let naive = timestamp_wall_clock(seconds, micros, offset)?;
            // CPython probes a day earlier to detect a DST fold, which can raise at year 1.
            timestamp_wall_clock(seconds - 86_400, micros, offset)?;
            DateTime {
                naive,
                offset_seconds: None,
                timezone_name: None,
                tzinfo_ref: None,
            }
        };
        attach_or_allocate_tzinfo_ref(&mut dt, tz_ref, vm.heap);
        Ok(CallResult::Value(Value::allocate(dt, vm.heap)))
    }

    #[pyclassmethod(Utcfromtimestamp)]
    fn utcfromtimestamp(_: StaticStrings, _: TypeRef, args: ArgValues, vm: &mut VM<'_>) -> RunResult<CallResult> {
        let timestamp = args.get_one_arg("datetime.utcfromtimestamp", vm.heap)?;
        defer_drop!(timestamp, vm);
        let (seconds, micros) = timestamp_parts(timestamp, TimestampRounding::HalfEven, vm)?
            .ok_or_else(|| ExcType::type_error_not_real_number(&timestamp.py_type_name(vm)))?;
        naive_value(timestamp_wall_clock(seconds, micros, 0)?, vm).map(CallResult::Value)
    }

    #[pyclassmethod(Utcnow)]
    fn utcnow(_: StaticStrings, _: TypeRef, args: ArgValues, vm: &mut VM<'_>) -> RunResult<CallResult> {
        args.check_zero_args("datetime.utcnow", vm.heap)?;
        time_module::utcnow(vm)
    }

    #[pyclassmethod(Now)]
    fn now(_name: StaticStrings, _class: TypeRef, args: ArgValues, vm: &mut VM<'_>) -> RunResult<CallResult> {
        class_now(vm, args)
    }

    #[pyclassmethod(Strptime)]
    fn strptime(_name: StaticStrings, _class: TypeRef, args: ArgValues, vm: &mut VM<'_>) -> RunResult<CallResult> {
        let heap = &mut *vm.heap;
        let interns = vm.interns;
        let (date_string_val, format_val) = args.get_two_args("datetime.strptime", heap)?;

        let date_string = date::extract_str_arg(&date_string_val, "strptime", heap, interns);
        let fmt = date::extract_str_arg(&format_val, "strptime", heap, interns);
        date_string_val.drop_with(heap);
        format_val.drop_with(heap);
        let date_string = date_string?;
        let fmt = fmt?;

        let strptime::ParsedTime {
            wall: naive,
            second,
            offset_seconds,
            ..
        } = strptime::parse(&date_string, &fmt, vm.env.os_policy, heap.tracker())?;

        if !year_in_python_range(naive.date().year()) {
            return Err(SimpleException::new_msg(ExcType::ValueError, "year is out of range").into());
        }
        if let Some(offset_seconds) = offset_seconds {
            timezone::check_offset_seconds(offset_seconds)?;
        }
        if second > 59 {
            return Err(ExcType::second_out_of_range(second));
        }

        let mut dt = DateTime {
            naive,
            offset_seconds,
            timezone_name: None,
            tzinfo_ref: None,
        };
        attach_or_allocate_tzinfo_ref(&mut dt, None, heap);
        Ok(CallResult::Value(Value::allocate(dt, heap)))
        // drop-lint: ignore drop std::result::Result<std::string::String, exception_private::RunError> -- TODO: triage
    }

    #[pyclassmethod(Fromisoformat)]
    fn fromisoformat(_name: StaticStrings, _class: TypeRef, args: ArgValues, vm: &mut VM<'_>) -> RunResult<CallResult> {
        let heap = &mut *vm.heap;
        let interns = vm.interns;
        let value = args
            .reject_kwargs("datetime.fromisoformat", heap)?
            .get_one_arg("datetime.fromisoformat", heap)?;
        let s = date::extract_str_arg(&value, "fromisoformat", heap, interns);
        value.drop_with(heap);
        let s = s?;

        // An ISO week date part (`YYYY-Www[-D]`) is rewritten as `YYYY-MM-DD` before parsing the rest.
        let date_len = if s.as_bytes().get(8) == Some(&b'-') { 10 } else { 8 };
        let rewritten = match s.get(..date_len).and_then(date::parse_iso_week_date) {
            Some(date) => Some(format!("{}{}", date?, &s[date_len..])),
            None => None,
        };
        let source = rewritten.as_deref().unwrap_or(&s);
        let hour_24 = rewrite_datetime_hour_24(source);
        let dt = parse_iso_datetime(hour_24.as_deref().unwrap_or(source), heap)
            .ok_or_else(|| SimpleException::new_msg(ExcType::ValueError, format!("Invalid isoformat string: '{s}'")))?;
        // Hold the parsed value in a guard so a failed hour-24 check still
        // releases `tzinfo_ref` through `drop_with`.
        let mut dt_guard = DropGuard::new(dt, heap);
        if hour_24.is_some() {
            if !is_midnight(dt_guard.as_parts().0) {
                return Err(time::hour_24_not_midnight());
            }
            roll_hour_24_to_next_day(dt_guard.as_parts_mut().0)?;
        }

        let (dt, heap) = dt_guard.into_parts();
        Ok(CallResult::Value(Value::allocate(dt, heap)))
    }

    /// Uses the time's zone when `tzinfo` is omitted. Passing `None` drops the zone.
    #[pyclassmethod(Combine)]
    fn combine(_name: StaticStrings, _class: TypeRef, args: ArgValues, vm: &mut VM<'_>) -> RunResult<CallResult> {
        let CombineArgs { date, time, tzinfo } = CombineArgs::from_args(args, vm)?;
        defer_drop!(date, vm);
        defer_drop!(time, vm);
        // Guarded before the two type checks below, since both can fail while
        // holding the caller's `tzinfo` reference.
        defer_drop!(tzinfo, vm);

        let date_part = combine_date_part(date, vm)?;
        let time_part = combine_time_part(time, vm)?;

        // Absent keeps the time's zone; present (including `None`) replaces it.
        // Either way the zone is borrowed, so the guard above has to outlive
        // `combine_allocate` — which takes its own ref via `from_components`.
        match tzinfo.as_ref() {
            None => {
                let tz = (time::attached_timezone(&time_part, vm.heap), time_part.tzinfo_ref());
                combine_allocate(vm, date_part, &time_part, tz)
            }
            Some(tzinfo) => {
                let tz = tzinfo_from_value(tzinfo, vm.heap, vm.interns)?;
                combine_allocate(vm, date_part, &time_part, tz)
            }
        }
        .map(CallResult::Value)
        // drop-lint: ignore drop types::time::Time -- TODO: triage
    }
}

#[cfg(test)]
#[path = "../../tests/unit/datetime.rs"]
mod tests;
