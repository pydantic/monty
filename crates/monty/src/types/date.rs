//! Python `datetime.date` implementation.
//!
//! Monty stores dates with `jiff::civil::Date` and keeps CPython-compatible
//! constructor validation and arithmetic behavior.

use std::{
    borrow::Cow,
    collections::hash_map::DefaultHasher,
    fmt::Write,
    hash::{Hash, Hasher},
};

use jiff::{
    SignedDuration,
    civil::{self, Date as CivilDate, ISOWeekDate, Weekday},
    fmt::{
        StdFmtWrite,
        strtime::{BrokenDownTime, Config, PosixCustom},
    },
};
use monty_macros::pyattrs;
use monty_types::{MontyDate, OsFunctionCall, ResourceTracker};

use crate::{
    args::{ArgValues, CInt, FromArgs, StrArg},
    bytecode::{CallResult, VM},
    comparison::RichCompareOp,
    defer_drop,
    exception_private::{ExcType, ExcTypeExt, RunError, RunResult, SimpleException},
    hash::HashValue,
    heap::{DropWithContext, Heap, HeapId, HeapItem, HeapObjectRead, HeapReadOutput, HeapReader},
    intern::{Interns, StaticStrings},
    modules::time,
    py_attrs::{MethodCall, PyAttrs},
    py_value::PyValue,
    string_builder::StringBuilder,
    types::{
        LazyHeapSet, NamedTuple, PyTrait, TimeDelta, Type, TypeRef, datetime,
        str::PyStr,
        timedelta,
        timezone::{format_offset_compact, format_offset_hms, tzname_string},
    },
    value::{EitherStr, Value},
};

const MICROSECONDS_PER_DAY: i128 = 86_400_000_000;

/// English weekday abbreviations from Monday, as `ctime()` and `time.asctime()` print them.
pub(crate) const WEEKDAY_ABBREVIATIONS: [&str; 7] = ["Mon", "Tue", "Wed", "Thu", "Fri", "Sat", "Sun"];
/// English month abbreviations from January, as `ctime()` and `time.asctime()` print them.
pub(crate) const MONTH_ABBREVIATIONS: [&str; 12] = [
    "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
];

/// `datetime.date` storage backed by `jiff::civil::Date`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, serde::Serialize, serde::Deserialize)]
pub(crate) struct Date(pub(crate) CivilDate);

impl Hash for Date {
    fn hash<H: Hasher>(&self, state: &mut H) {
        // Dumps persist the former packed date hash: year, ordinal, common-year bit,
        // and the preceding December 31's nonzero Monday-based weekday.
        let year = i32::from(self.0.year());
        let january = civil::date(self.0.year(), 1, 1);
        let weekday = i32::from(january.weekday().to_monday_zero_offset());
        let previous = (weekday + 5) % 7 + 1;
        let common = i32::from(!self.0.in_leap_year()) << 3;
        ((year << 13) | (i32::from(self.0.day_of_year()) << 4) | common | previous).hash(state);
    }
}

impl Date {
    fn weekday(self, args: ArgValues, heap: &mut HeapReader<'_>) -> RunResult<Value> {
        args.check_zero_args("date.weekday", heap)?;
        Ok(Value::Int(i64::from(self.0.weekday().to_monday_zero_offset())))
    }

    fn isoweekday(self, args: ArgValues, heap: &mut HeapReader<'_>) -> RunResult<Value> {
        args.check_zero_args("date.isoweekday", heap)?;
        Ok(Value::Int(i64::from(self.0.weekday().to_monday_one_offset())))
    }
}

/// Creates a date from validated civil components.
///
/// Error messages match CPython 3.14 format exactly.
pub(crate) fn from_ymd(year: i32, month: i32, day: i32) -> RunResult<Date> {
    if !(1..=9999).contains(&year) {
        return Err(year_out_of_range(year));
    }
    if !(1..=12).contains(&month) {
        return Err(
            SimpleException::new_msg(ExcType::ValueError, format!("month must be in 1..12, not {month}")).into(),
        );
    }
    let date = i8::try_from(day).ok().and_then(|day| {
        CivilDate::new(
            i16::try_from(year).expect("validated year"),
            i8::try_from(month).expect("validated month"),
            day,
        )
        .ok()
    });
    let Some(date) = date else {
        return Err(day_out_of_range_error(day, month, year));
    };
    Ok(Date(date))
}

/// `date`'s year-range error, raised both by construction and by the probe
/// [`datetime.astimezone`](super::datetime) makes a day either side of a value.
pub(crate) fn year_out_of_range(year: impl Into<i64>) -> RunError {
    let year = year.into();
    SimpleException::new_msg(ExcType::ValueError, format!("year must be in 1..9999, not {year}")).into()
}

/// The proleptic Gregorian year of the day `days` after the Unix epoch (1970-01-01),
/// for any `i64` (Howard Hinnant's `civil_from_days`).
pub(crate) fn civil_year_from_days(days: i64) -> i64 {
    let shifted = days + 719_468;
    let era = shifted.div_euclid(146_097);
    let day_of_era = shifted - era * 146_097;
    let year_of_era = (day_of_era - day_of_era / 1460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    // Years run March to February here, so January and February belong to the next one.
    let march_based_month = (5 * day_of_year + 2) / 153;
    year_of_era + era * 400 + i64::from(march_based_month >= 10)
}

/// Produces a CPython-compatible error for an invalid day value.
///
/// Format: `"day {day} must be in range 1..{max_day} for month {month} in year {year}"`
fn day_out_of_range_error(day: i32, month: i32, year: i32) -> RunError {
    let max_day = max_day_for_month(year, month);
    SimpleException::new_msg(
        ExcType::ValueError,
        format!("day {day} must be in range 1..{max_day} for month {month} in year {year}"),
    )
    .into()
}

/// Returns the maximum valid day for a given month and year.
fn max_day_for_month(year: i32, month: i32) -> u32 {
    CivilDate::new(
        i16::try_from(year).expect("validated year"),
        i8::try_from(month).expect("validated month"),
        1,
    )
    .map_or(31, |date| {
        u32::try_from(date.days_in_month()).expect("positive day count")
    })
}

/// Creates a date from a proleptic Gregorian ordinal value.
pub(crate) fn from_ordinal(ordinal: i32) -> RunResult<Date> {
    let Ok(date) =
        civil::date(1970, 1, 1).checked_add(SignedDuration::from_secs((i64::from(ordinal) - 719_163) * 86_400))
    else {
        return Err(date_value_out_of_range());
    };
    if !(1..=9999).contains(&date.year()) {
        return Err(date_value_out_of_range());
    }
    Ok(Date(date))
}

/// CPython's `OverflowError` for arithmetic that leaves years 1 to 9999.
pub(crate) fn date_value_out_of_range() -> RunError {
    ExcType::overflow_error("date value out of range")
}

/// Returns the proleptic Gregorian ordinal (`1 == 0001-01-01`) for a date.
#[must_use]
pub(crate) fn to_ordinal(date: Date) -> i32 {
    i32::try_from(date.0.duration_since(civil::date(1, 1, 1)).as_secs() / 86_400 + 1).expect("civil ordinal fits i32")
}

/// Returns civil components `(year, month, day)`.
#[must_use]
pub(crate) fn to_ymd(date: Date) -> (i32, u32, u32) {
    (
        i32::from(date.0.year()),
        u32::try_from(date.0.month()).expect("positive month"),
        u32::try_from(date.0.day()).expect("positive day"),
    )
}

/// The host-value form of a date.
#[must_use]
pub(crate) fn to_monty_date(date: Date) -> MontyDate {
    let (year, month, day) = to_ymd(date);
    MontyDate {
        year,
        month: u8::try_from(month).expect("month is always 1..=12"),
        day: u8::try_from(day).expect("day is always 1..=31"),
    }
}

/// The `datetime.IsoCalendarDate` that `isocalendar()` returns.
///
/// A tuple subclass in CPython; here an internal named tuple, so it has no
/// class object (see `limitations/datetime.md`).
pub(crate) fn isocalendar_value(date: Date, vm: &mut VM<'_>) -> Value {
    let iso = date.0.iso_week_date();
    let named_tuple = NamedTuple::new(
        EitherStr::Interned(vm.interns.intern_static(StaticStrings::IsoCalendarDate)),
        [StaticStrings::Year, StaticStrings::Week, StaticStrings::Weekday]
            .into_iter()
            .map(|name| EitherStr::Interned(vm.interns.intern_static(name)))
            .collect(),
        vec![
            Value::Int(i64::from(iso.year())),
            Value::Int(i64::from(iso.week())),
            Value::Int(i64::from(iso.weekday().to_monday_one_offset())),
        ],
    );
    Value::allocate(named_tuple, vm.heap)
}

/// Constructor for `date(year, month, day)`.
pub(crate) fn init(vm: &mut VM<'_>, args: ArgValues) -> RunResult<Value> {
    let DateInitArgs { year, month, day } = DateInitArgs::from_args(args, vm)?;
    let fields = [year, month, day];
    defer_drop!(fields, vm);
    let [year, month, day] = fields;
    let date = from_ymd(c_int(year, vm)?, c_int(month, vm)?, c_int(day, vm)?)?;
    Ok(Value::allocate(date, vm.heap))
}

/// Arguments to `date(year, month, day)`.
#[derive(FromArgs)]
#[from_args(name = "date", style = c_named, at_most_total)]
struct DateInitArgs {
    year: Value,
    month: Value,
    day: Value,
}

/// ISO week date components for `date.fromisocalendar()`.
#[derive(FromArgs)]
#[from_args(name = "fromisocalendar", style = c_named, at_most_total)]
struct FromIsoCalendarArgs {
    year: CInt,
    week: CInt,
    day: CInt,
}

/// Constructs a `Date` from a proleptic Gregorian day ordinal.
pub(crate) fn date_from_ordinal(ordinal: i32) -> RunResult<Date> {
    if ordinal < 1 {
        return Err(SimpleException::new_msg(ExcType::ValueError, "ordinal must be >= 1").into());
    }
    if ordinal > 3_652_059 {
        let year = civil_year_from_days(i64::from(ordinal) - 719_163);
        return Err(year_out_of_range(year));
    }
    let date = civil::date(1970, 1, 1)
        .checked_add(SignedDuration::from_secs((i64::from(ordinal) - 719_163) * 86_400))
        .expect("ordinal in 1..=3_652_059 is always a valid Gregorian date");
    Ok(Date(date))
}

/// Parses an ISO 8601 date string into a `Date`.
///
/// Uses speedate for Python-compatible ISO 8601 parsing.
fn parse_iso_date(s: &str) -> Option<Date> {
    let parsed = speedate::Date::parse_bytes(s.as_bytes()).ok()?;
    // drop-lint: allow Result::ok RunError -- TODO: triage
    from_ymd(i32::from(parsed.year), i32::from(parsed.month), i32::from(parsed.day)).ok()
}

/// Parses the ISO week date forms `YYYY-Www`, `YYYY-Www-D`, `YYYYWww` and
/// `YYYYWwwD`, which CPython's `fromisoformat` accepts since 3.11 (an omitted
/// day is day 1; the compact forms are the same dates without separators).
///
/// Returns `None` for any other string, so callers fall back to the calendar-date
/// grammar and its `Invalid isoformat string` error. A valid week date past
/// `9999-12-31` raises CPython's year error, as `fromisocalendar` does.
pub(crate) fn parse_iso_week_date(s: &str) -> Option<RunResult<CivilDate>> {
    let b = s.as_bytes();
    let (week, day) = match (b.get(4), b.get(5), b.len()) {
        // Compact `YYYYWww`, and `YYYYWwwD` with the weekday digit.
        (Some(b'W'), _, len @ (7 | 8)) => (&b[5..7], (len == 8).then(|| &b[7..8])),
        // Extended `YYYY-Www`, and `YYYY-Www-D` with the weekday digit.
        (Some(b'-'), Some(b'W'), 8) => (&b[6..8], None),
        (Some(b'-'), Some(b'W'), 10) if b[8] == b'-' => (&b[6..8], Some(&b[9..10])),
        _ => return None,
    };
    let number = |digits: &[u8]| {
        digits
            .iter()
            .try_fold(0_i16, |n, &c| c.is_ascii_digit().then(|| n * 10 + i16::from(c - b'0')))
    };
    let year = number(&b[0..4]).filter(|year| *year >= 1)?;
    let week = number(week)?;
    let day = match day {
        Some(day) => number(day)?,
        None => 1,
    };
    match iso_week_to_date(year, week.into(), day.into()) {
        Ok(date) => Some(Ok(date)),
        Err(IsoWeekError::YearOverflow) => Some(Err(year_out_of_range(10_000))),
        Err(IsoWeekError::Week | IsoWeekError::Weekday) => None,
    }
}

/// The length of the ISO week date part a string starts with, if any; used by
/// `datetime.fromisoformat` to split the date from the time component. This
/// mirrors CPython's `_find_isoformat_datetime_separator`: every character is
/// allowed as the separator, so the split can only be guessed — a digit after
/// the week or the day might belong to the following `HH` pair instead.
pub(crate) fn iso_week_date_len(s: &str) -> Option<usize> {
    let b = s.as_bytes();
    match (b.get(4), b.get(5)) {
        // Compact `YYYYWww` (7) or `YYYYWwwd` (8): scan the digit run after the
        // week. Time digits come in pairs, so if the run ends at an even index
        // it starts with the separator (`YYYYWww`), and if it ends at an odd
        // index it ends inside an `HH` pair and its first digit is the weekday
        // (`YYYYWwwd`); a run of 0 or 1 digits ends on the separator itself.
        (Some(b'W'), _) => {
            let mut idx = 7;
            while b.get(idx).is_some_and(u8::is_ascii_digit) {
                idx += 1;
            }
            Some(if idx < 9 {
                idx
            } else if idx % 2 == 0 {
                7
            } else {
                8
            })
        }
        // Extended `YYYY-Www` (8), and `YYYY-Www-D` (10) — unless a digit
        // follows the day, which makes an `HH` pair likelier than a separated
        // weekday, so the date is read as `YYYY-Www` with a `-` separator.
        (Some(b'-'), Some(b'W')) => Some(
            if b.len() > 8 && b[8] == b'-' && !(b.len() > 10 && b.get(10).is_some_and(u8::is_ascii_digit)) {
                10
            } else {
                8
            },
        ),
        _ => None,
    }
}

/// Why [`iso_week_to_date`] rejected its input; callers choose the error to raise.
enum IsoWeekError {
    Week,
    Weekday,
    YearOverflow,
}

/// Converts an ISO year, week and weekday (1 = Monday) to a date, for both
/// `fromisocalendar` and the week-date form of `fromisoformat`.
fn iso_week_to_date(year: i16, week: i32, day: i32) -> Result<CivilDate, IsoWeekError> {
    // December 28 always belongs to the last ISO week of its year.
    if !(1..=i32::from(civil::date(year, 12, 28).iso_week_date().week())).contains(&week) {
        return Err(IsoWeekError::Week);
    }
    let weekday = i8::try_from(day)
        .ok()
        .and_then(|day| Weekday::from_monday_one_offset(day).ok())
        .ok_or(IsoWeekError::Weekday)?;
    ISOWeekDate::new(year, i8::try_from(week).expect("validated week"), weekday)
        .map(ISOWeekDate::date)
        .map_err(|_| IsoWeekError::YearOverflow)
}

/// Allocates a `date` from already-in-range components.
///
/// For Rust-side construction where the values are known good (the `date.min` /
/// `date.max` class constants); anything derived from user input must go
/// through [`from_ymd`] so the components are validated.
pub(crate) fn allocate_ymd(year: i32, month: i32, day: i32, heap: &Heap) -> Value {
    // drop-lint: ignore call std::result::Result<types::date::Date, exception_private::RunError> -- TODO: triage
    let date = from_ymd(year, month, day).expect("caller guarantees in-range date components");
    Value::allocate(date, heap)
}

/// Extracts a string from a `Value` for use by classmethods.
pub(crate) fn extract_str_arg(value: &Value, method_name: &str, heap: &Heap, interns: &Interns) -> RunResult<String> {
    value.as_str_heap(heap, interns).map(str::to_owned).ok_or_else(|| {
        let got = value.py_type_heap(heap).cpython_arg_name(heap, interns);
        ExcType::type_error(format!("{method_name}() argument must be str, not {got}"))
    })
}

impl HeapItem for Date {
    fn py_dec_ref_ids(&mut self, _stack: &mut Vec<HeapId>) {}
}

/// `HeapRead`-based dispatch for `Date`, enabling the `HeapReadOutput` enum to
/// delegate `PyTrait` calls to heap-resident dates.
impl<'h> PyTrait<'h> for HeapObjectRead<'h, Date> {
    fn py_type(&self, _vm: &VM<'h>) -> TypeRef {
        Type::Date.into()
    }

    fn py_eq_impl(&self, other: &Value, vm: &mut VM<'h>) -> RunResult<Option<bool>> {
        let Some(other) = other.read_as::<Date>(vm.heap) else {
            return Ok(None);
        };
        Ok(Some(*self.get(vm.heap) == *other.get(vm.heap)))
    }

    fn py_hash(&self, vm: &mut VM<'h>) -> RunResult<Option<HashValue>> {
        let mut hasher = DefaultHasher::new();
        self.get(vm.heap).hash(&mut hasher);
        Ok(Some(HashValue::new(hasher.finish())))
    }

    fn py_richcompare_impl(&self, other: &Value, op: RichCompareOp, vm: &mut VM<'h>) -> RunResult<Value> {
        if let Some(HeapReadOutput::Date(other)) = other.read_heap(vm) {
            Ok(op.apply(self.get(vm.heap).partial_cmp(other.get(vm.heap))))
        } else {
            Ok(Value::NotImplemented)
        }
    }

    fn py_repr_fmt(&self, f: &mut impl Write, vm: &mut VM<'h>, _heap_ids: &mut LazyHeapSet) -> RunResult<()> {
        let (year, month, day) = to_ymd(*self.get(vm.heap));
        write!(f, "datetime.date({year}, {month}, {day})")?;
        Ok(())
    }

    fn py_str(&self, vm: &mut VM<'h>) -> RunResult<Value> {
        let (year, month, day) = to_ymd(*self.get(vm.heap));
        Ok(Value::from_str(format!("{year:04}-{month:02}-{day:02}"), vm.heap))
    }

    fn py_add_impl(&self, other: &Value, vm: &mut VM<'h>) -> RunResult<Option<Value>> {
        let Some(other) = other.read_as::<TimeDelta>(vm.heap) else {
            return Ok(None);
        };
        py_add(*self.get(vm.heap), *other.get(vm.heap), vm.heap).map(Some)
    }

    fn py_sub_impl(&self, other: &Value, vm: &mut VM<'h>) -> RunResult<Option<Value>> {
        match other.read_heap(vm) {
            Some(HeapReadOutput::Date(other)) => Ok(py_sub_date(*self.get(vm.heap), *other.get(vm.heap), vm.heap)),
            Some(HeapReadOutput::TimeDelta(other)) => {
                py_sub_timedelta(*self.get(vm.heap), *other.get(vm.heap), vm.heap).map(Some)
            }
            _ => Ok(None),
        }
    }

    fn py_getattr(&self, attr: &PyStr<'h>, vm: &mut VM<'h>) -> RunResult<Option<CallResult>> {
        let (year, month, day) = to_ymd(*self.get(vm.heap));
        match attr.static_string(vm) {
            Some(StaticStrings::Year) => Ok(Some(CallResult::Value(Value::Int(i64::from(year))))),
            Some(StaticStrings::Month) => Ok(Some(CallResult::Value(Value::Int(i64::from(month))))),
            Some(StaticStrings::Day) => Ok(Some(CallResult::Value(Value::Int(i64::from(day))))),
            _ => Ok(None),
        }
    }
}

/// `date - date` returns a timedelta with the difference in days.
pub(crate) fn py_sub_date(a: Date, b: Date, heap: &Heap) -> Option<Value> {
    let diff_days = i64::from(to_ordinal(a)) - i64::from(to_ordinal(b));
    // drop-lint: allow Result::ok RunError -- TODO: triage
    let delta = timedelta::from_total_microseconds(i128::from(diff_days) * MICROSECONDS_PER_DAY).ok()?;
    Some(Value::allocate(delta, heap))
}

/// `date + timedelta` helper.
pub(crate) fn py_add(date: Date, delta: TimeDelta, heap: &Heap) -> RunResult<Value> {
    let (days, _, _) = timedelta::components(&delta);
    let value = offset_days(date, days)?;
    Ok(Value::allocate(value, heap))
}

/// `date - timedelta` helper.
pub(crate) fn py_sub_timedelta(date: Date, delta: TimeDelta, heap: &Heap) -> RunResult<Value> {
    let (days, _, _) = timedelta::components(&delta);
    let value = offset_days(date, -days)?;
    Ok(Value::allocate(value, heap))
}

/// The date `days` after `date`, or CPython's `OverflowError` outside years 1 to 9999.
fn offset_days(date: Date, days: i32) -> RunResult<Date> {
    // A timedelta has at most 999999999 days, so this cannot overflow `i32`
    from_ordinal(to_ordinal(date) + days)
}

/// Formats a [`Date`] with a `strftime` directive string, shared by the
/// `date.strftime()` method and f-string formatting (`f"{d:%Y-%m-%d}"`).
///
/// Unknown directives pass through verbatim, matching glibc/Linux CPython.
/// Zone directives are empty because a date has no timezone.
pub(crate) fn format_date_strftime(date: Date, format: &str, tracker: &ResourceTracker) -> RunResult<String> {
    // Anchored at midnight so time directives render CPython's zeros
    // (`date(2024, 6, 15).strftime('%H:%M')` is `'00:00'` on both) rather than
    // failing for want of a time component.
    let anchored = date.0.at(0, 0, 0, 0);
    let format = rewrite_zone_directives(format, None, None, tracker)?;
    render_strftime(anchored, &format, tracker)
}

/// Formats CPython's `date.ctime()` and `datetime.ctime()` layout, `'Mon Jan  1 05:06:07 2024'`.
///
/// Any timezone is ignored. Unlike `time.asctime()`, the year is zero-padded to four digits.
pub(crate) fn format_ctime(wall: civil::DateTime) -> String {
    let weekday = WEEKDAY_ABBREVIATIONS[usize::from(wall.weekday().to_monday_zero_offset().unsigned_abs())];
    let month = MONTH_ABBREVIATIONS[usize::try_from(wall.month() - 1).expect("month in 1..=12")];
    format!(
        "{weekday} {month} {:2} {:02}:{:02}:{:02} {:04}",
        wall.day(),
        wall.hour(),
        wall.minute(),
        wall.second(),
        wall.year()
    )
}

/// Substitutes the zone directives CPython fills from `utcoffset()` and
/// `tzname()`: `%z` (`±HHMM[SS]`), `%:z` (`±HH:MM[:SS]`) and `%Z` (the zone
/// name), all empty for a naive value. Jiff renders the naive components
/// and cannot supply them. A `%` in the name is doubled to stay literal.
/// Every `%Z` copies the name, so the output is built against the tracker.
pub(crate) fn rewrite_zone_directives<'f>(
    format: &'f str,
    offset_seconds: Option<i32>,
    name: Option<&str>,
    tracker: &ResourceTracker,
) -> RunResult<Cow<'f, str>> {
    // One byte-pair pass: three `str::contains` calls cost more than the whole
    // Jiff render on a short format. `%%z` and `%:` without `z` pass here
    // and are handled by the loop below.
    let may_have_zone = format
        .as_bytes()
        .windows(2)
        .any(|pair| pair[0] == b'%' && matches!(pair[1], b'z' | b'Z' | b':'));
    if !may_have_zone {
        return Ok(Cow::Borrowed(format));
    }
    let zone_name = offset_seconds.map(|offset| tzname_string(offset, name).replace('%', "%%"));
    let mut out = StringBuilder::with_capacity(format.len(), tracker)?;
    let mut rest = format;
    while let Some(percent) = rest.find('%') {
        let (before, from_percent) = rest.split_at(percent);
        out.push_str(before)?;
        let directive = &from_percent[1..];
        let consumed = if let Some(after) = directive.strip_prefix('z') {
            if let Some(offset) = offset_seconds {
                out.push_str(&format_offset_compact(offset))?;
            }
            directive.len() - after.len() + 1
        } else if let Some(after) = directive.strip_prefix(":z") {
            if let Some(offset) = offset_seconds {
                out.push_str(&format_offset_hms(offset))?;
            }
            directive.len() - after.len() + 1
        } else if let Some(after) = directive.strip_prefix('Z') {
            if let Some(zone_name) = &zone_name {
                out.push_str(zone_name)?;
            }
            directive.len() - after.len() + 1
        } else {
            // Copy the directive whole, so `%%z` consumes `%%` and leaves `z` as text.
            out.push('%')?;
            match directive.chars().next() {
                Some(c) => {
                    out.push(c)?;
                    1 + c.len_utf8()
                }
                None => 1,
            }
        };
        rest = &from_percent[consumed..];
    }
    out.push_str(rest)?;
    out.finish_raw().map(Cow::Owned)
}

/// Formats civil components without panicking on unsupported directives.
/// POSIX locale names and literal unknown directives preserve sandbox behavior.
pub(crate) fn render_strftime(datetime: civil::DateTime, format: &str, tracker: &ResourceTracker) -> RunResult<String> {
    let mut out = StringBuilder::new(tracker);
    let broken = BrokenDownTime::from(datetime);
    let config = Config::new().custom(PosixCustom::new()).lenient(true);
    let mut rest = format;
    while let Some(at) = rest.find('%') {
        let (literal, directive) = rest.split_at(at);
        out.push_str(literal)?;
        if directive.starts_with("%#z") {
            return Err(invalid_strftime_error());
        }
        let (end, conversion) = strftime_directive(directive);
        let spec = &directive[..end];
        // Only glibc's conversions reach Jiff, so its extensions (`%q`, `%.f`, `%N`) stay literal.
        let jiff_spec = match conversion {
            Some('s') => {
                let seconds = datetime::epoch_duration(datetime).as_nanos().div_euclid(1_000_000_000);
                out.push_str(&seconds.to_string())?;
                None
            }
            // CPython substitutes only a bare `%f`, always six digits.
            Some('f') if end == 2 => Some("%6f"),
            Some(c) if GLIBC_CONVERSIONS.contains(c) => Some(spec),
            _ => {
                out.push_str(spec)?;
                None
            }
        };
        if let Some(jiff_spec) = jiff_spec
            && broken
                .format_with_config(&config, jiff_spec, &mut StdFmtWrite(&mut out))
                .is_err()
        {
            // A resource error is retained by the builder and takes precedence.
            out.finish_raw()?;
            return Err(invalid_strftime_error());
        }
        rest = &directive[end..];
    }
    out.push_str(rest)?;
    out.finish_raw()
}

/// glibc's `strftime` conversions; any other directive is copied through verbatim.
const GLIBC_CONVERSIONS: &str = "%ABCDFGHIMPRSTUVWXYZabcdeghjklmnprstuwxyz";

/// Splits a `%` directive into its byte length and conversion, after glibc's flags and width.
/// `%:z` keeps its colon; `None` means the format ended mid-directive.
fn strftime_directive(directive: &str) -> (usize, Option<char>) {
    let mut start = directive[1..]
        .find(|c: char| !matches!(c, '-' | '_' | '0' | '^' | '#') && !c.is_ascii_digit())
        .map_or(directive.len(), |at| 1 + at);
    if directive[start..].starts_with(":z") {
        start += 1;
    }
    match directive[start..].chars().next() {
        Some(c) => (start + c.len_utf8(), Some(c)),
        None => (start, None),
    }
}

/// The `ValueError` for unsupported offset-dependent directives (`%#z`).
///
/// Unrecognised directives no longer reach this path — the lenient parser
/// emits them verbatim to match glibc/Linux CPython (`strftime('%Q') == '%Q'`),
/// rather than CPython's macOS behaviour (`'Q'`) which we deliberately don't
/// follow; see `limitations/datetime.md`.
pub(crate) fn invalid_strftime_error() -> RunError {
    SimpleException::new_msg(ExcType::ValueError, "Invalid format string".to_owned()).into()
}

/// Argument shape for `date.strftime(format)` and `datetime.strftime(format)`.
///
/// CPython implements `strftime` as a C method and reports errors with the
/// bare method name (no class prefix), so we use `style = c_named` + the
/// `"strftime"` descriptor — matching wordings like
/// `strftime() missing required argument 'format' (pos 1)` and
/// `strftime() takes at most 1 argument (2 given)`.
///
#[derive(FromArgs)]
#[from_args(name = "strftime", style = c_named, at_most_total, bad_arg_named)]
pub(crate) struct StrftimeArgs {
    pub(crate) format: StrArg,
}

/// Optional positional-or-keyword date components; omitted fields keep their original values.
#[derive(FromArgs)]
#[from_args(name = "replace", style = c_named, at_most_total)]
struct DateReplaceArgs {
    #[from_args(default)]
    year: Option<CInt>,
    #[from_args(default)]
    month: Option<CInt>,
    #[from_args(default)]
    day: Option<CInt>,
}

/// Adapts date descriptors to the datetime payload while preserving method-specific results.
pub(crate) fn call_subtype_descriptor<'h>(
    receiver: &mut PyValue<'h>,
    attr: &PyStr<'h>,
    call: MethodCall,
    args: ArgValues,
    vm: &mut VM<'h>,
) -> RunResult<CallResult> {
    match receiver {
        PyValue::DateTime(datetime) => call_datetime_descriptor(datetime, attr, call, args, vm),
        _ => call(receiver, args, vm),
    }
}

/// `date` descriptors read the date portion of a datetime unless the method uses its time fields.
fn call_datetime_descriptor<'h>(
    value: &mut HeapObjectRead<'h, datetime::DateTime>,
    attr: &PyStr<'h>,
    call: MethodCall,
    args: ArgValues,
    vm: &mut VM<'h>,
) -> RunResult<CallResult> {
    let name = attr.static_string(vm);
    let date = value.get(vm.heap).date();
    match name {
        Some(StaticStrings::Strftime) => {
            return datetime::PyDateTimeImpl::strftime(value, args, vm).map(CallResult::Value);
        }
        Some(StaticStrings::Weekday) => return date.weekday(args, vm.heap).map(CallResult::Value),
        Some(StaticStrings::Isoweekday) => return date.isoweekday(args, vm.heap).map(CallResult::Value),
        Some(StaticStrings::Toordinal) => return ordinal_value(date, args, vm).map(CallResult::Value),
        _ => {}
    }
    let receiver = Value::allocate(date, vm.heap);
    defer_drop!(receiver, vm);
    let result = call(&mut receiver.py_value(vm), args, vm)?;
    if name != Some(StaticStrings::Replace) {
        return Ok(result);
    }
    let CallResult::Value(value) = &result else {
        return Ok(result);
    };
    let Some((year, month, day)) = value.read_as::<Date>(vm.heap).map(|date| to_ymd(*date.get(vm.heap))) else {
        return Ok(result);
    };
    result.drop_with(vm);
    // The inherited date descriptor constructs the receiver's type from date components only.
    Ok(CallResult::Value(datetime::allocate_naive(
        year,
        i32::try_from(month).expect("month in 1..=12"),
        i32::try_from(day).expect("day in 1..=31"),
        0,
        0,
        0,
        0,
        vm.heap,
    )))
}

fn ordinal_value(date: Date, args: ArgValues, vm: &mut VM<'_>) -> RunResult<Value> {
    args.check_zero_args("date.toordinal", vm.heap)?;
    Ok(Value::Int(i64::from(to_ordinal(date))))
}

pub(crate) struct PyDateImpl;

#[pyattrs]
impl<'heap> PyAttrs<'heap> for PyDateImpl {
    type Receiver = HeapObjectRead<'heap, Date>;

    #[pymethod(Isoformat)]
    fn isoformat<'h>(value: &mut HeapObjectRead<'h, Date>, args: ArgValues, vm: &mut VM<'h>) -> RunResult<Value> {
        args.check_zero_args("date.isoformat", vm.heap)?;
        let (year, month, day) = to_ymd(*value.get(vm.heap));
        Ok(Value::from_str(format!("{year:04}-{month:02}-{day:02}"), vm.heap))
    }

    #[pymethod(Strftime)]
    fn strftime<'h>(value: &mut HeapObjectRead<'h, Date>, args: ArgValues, vm: &mut VM<'h>) -> RunResult<Value> {
        let date = *value.get(vm.heap);
        let StrftimeArgs { format } = StrftimeArgs::from_args(args, vm)?;
        defer_drop!(format, vm);
        let formatted = format_date_strftime(date, format.as_str(vm), vm.heap.tracker())?;
        Ok(Value::from_str(formatted, vm.heap))
    }

    #[pymethod(Ctime)]
    fn ctime<'h>(value: &mut HeapObjectRead<'h, Date>, args: ArgValues, vm: &mut VM<'h>) -> RunResult<Value> {
        args.check_zero_args("date.ctime", vm.heap)?;
        let midnight = value.get(vm.heap).0.to_datetime(civil::Time::midnight());
        Ok(Value::from_str(format_ctime(midnight), vm.heap))
    }

    #[pymethod(Replace)]
    fn replace<'h>(value: &mut HeapObjectRead<'h, Date>, args: ArgValues, vm: &mut VM<'h>) -> RunResult<Value> {
        let (year, month, day) = to_ymd(*value.get(vm.heap));
        let DateReplaceArgs {
            year: new_year,
            month: new_month,
            day: new_day,
        } = DateReplaceArgs::from_args(args, vm)?;
        let new_date = from_ymd(
            new_year.map_or(year, |CInt(new)| new),
            new_month.map_or(i32::try_from(month).expect("month in 1..=12"), |CInt(new)| new),
            new_day.map_or(i32::try_from(day).expect("day in 1..=31"), |CInt(new)| new),
        )?;
        Ok(Value::allocate(new_date, vm.heap))
    }

    #[pymethod(Weekday)]
    fn weekday<'h>(value: &mut HeapObjectRead<'h, Date>, args: ArgValues, vm: &mut VM<'h>) -> RunResult<Value> {
        value.get(vm.heap).weekday(args, vm.heap)
    }

    #[pymethod(Isoweekday)]
    fn isoweekday<'h>(value: &mut HeapObjectRead<'h, Date>, args: ArgValues, vm: &mut VM<'h>) -> RunResult<Value> {
        value.get(vm.heap).isoweekday(args, vm.heap)
    }

    #[pymethod(Isocalendar)]
    fn isocalendar<'h>(value: &mut HeapObjectRead<'h, Date>, args: ArgValues, vm: &mut VM<'h>) -> RunResult<Value> {
        args.check_zero_args("date.isocalendar", vm.heap)?;
        Ok(isocalendar_value(*value.get(vm.heap), vm))
    }

    #[pymethod(Toordinal)]
    fn toordinal<'h>(value: &mut HeapObjectRead<'h, Date>, args: ArgValues, vm: &mut VM<'h>) -> RunResult<Value> {
        ordinal_value(*value.get(vm.heap), args, vm)
    }

    #[pymethod(Timetuple)]
    fn timetuple<'h>(value: &mut HeapObjectRead<'h, Date>, args: ArgValues, vm: &mut VM<'h>) -> RunResult<Value> {
        args.check_zero_args("date.timetuple", vm.heap)?;
        let midnight = value.get(vm.heap).0.to_datetime(civil::Time::midnight());
        Ok(time::naive_struct_time(midnight, vm))
    }

    #[pyclassmethod(Fromisocalendar)]
    fn fromisocalendar(_: StaticStrings, class: TypeRef, args: ArgValues, vm: &mut VM<'_>) -> RunResult<CallResult> {
        let FromIsoCalendarArgs {
            year: CInt(year),
            week: CInt(week),
            day: CInt(day),
        } = FromIsoCalendarArgs::from_args(args, vm)?;
        if !(1..=9999).contains(&year) {
            return Err(year_out_of_range(year));
        }
        let year = i16::try_from(year).expect("validated year");
        let date = iso_week_to_date(year, week, day).map_err(|err| match err {
            IsoWeekError::Week => ExcType::value_error(format!("Invalid week: {week}")),
            IsoWeekError::Weekday => ExcType::value_error(format!("Invalid weekday: {day} (range is [1, 7])")),
            IsoWeekError::YearOverflow => year_out_of_range(10_000),
        })?;
        if class == Type::DateTime {
            datetime::naive_value(date.at(0, 0, 0, 0), vm).map(CallResult::Value)
        } else {
            Ok(CallResult::Value(Value::allocate(Date(date), vm.heap)))
        }
    }

    #[pyclassmethod(Fromordinal)]
    fn fromordinal(_: StaticStrings, _: TypeRef, args: ArgValues, vm: &mut VM<'_>) -> RunResult<CallResult> {
        let ordinal = ordinal(args, "date.fromordinal", vm)?;
        let date = date_from_ordinal(ordinal)?;
        Ok(CallResult::Value(Value::allocate(date, vm.heap)))
    }

    #[pyclassmethod(Today)]
    fn today(_: StaticStrings, class: TypeRef, args: ArgValues, vm: &mut VM<'_>) -> RunResult<CallResult> {
        if class == Type::DateTime {
            args.check_zero_args("datetime.today", vm.heap)?;
            return datetime::class_now(vm, ArgValues::Empty);
        }

        args.check_zero_args("date.today", vm.heap)?;
        Ok(match datetime::sandbox_instant(vm)? {
            None => CallResult::OsCall(OsFunctionCall::DateToday),
            Some(utc) => {
                let local = datetime::sandbox_local_wall_clock(vm, utc)?;
                CallResult::Value(Value::allocate(Date(local.date()), vm.heap))
            }
        })
    }

    #[pyclassmethod(Fromisoformat)]
    fn fromisoformat(_: StaticStrings, _: TypeRef, args: ArgValues, vm: &mut VM<'_>) -> RunResult<CallResult> {
        let heap = &mut *vm.heap;
        let interns = vm.interns;
        let value = args
            .reject_kwargs("date.fromisoformat", heap)?
            .get_one_arg("date.fromisoformat", heap)?;
        let s = extract_str_arg(&value, "fromisoformat", heap, interns);
        value.drop_with(heap);
        let s = s?;

        let date = match parse_iso_week_date(&s) {
            Some(date) => Date(date?),
            None => parse_iso_date(&s).ok_or_else(|| {
                SimpleException::new_msg(ExcType::ValueError, format!("Invalid isoformat string: '{s}'"))
            })?,
        };
        Ok(CallResult::Value(Value::allocate(date, heap)))
    }

    #[pyclassmethod(Fromtimestamp)]
    fn fromtimestamp(_: StaticStrings, _: TypeRef, args: ArgValues, vm: &mut VM<'_>) -> RunResult<CallResult> {
        let value = args
            .reject_kwargs("date.fromtimestamp", vm.heap)?
            .get_one_arg("date.fromtimestamp", vm.heap)?;
        defer_drop!(value, vm);
        let (seconds, micros) = datetime::timestamp_parts(value, datetime::TimestampRounding::Floor, vm)?
            .ok_or_else(|| ExcType::type_error_not_real_number(&value.py_type_name(vm)))?;
        let offset = datetime::timestamp_zone(seconds, micros, &vm.env.os_policy.timezone).offset_seconds;
        let local = datetime::timestamp_wall_clock(seconds, micros, offset)?;
        Ok(CallResult::Value(Value::allocate(Date(local.date()), vm.heap)))
    }

    #[pyvalue(Min)]
    fn min(vm: &mut VM<'_>) -> Value {
        allocate_ymd(1, 1, 1, vm.heap)
    }

    #[pyvalue(Max)]
    fn max(vm: &mut VM<'_>) -> Value {
        allocate_ymd(9999, 12, 31, vm.heap)
    }

    #[pyvalue(Resolution)]
    fn resolution(vm: &mut VM<'_>) -> Value {
        timedelta::allocate_micros(timedelta::DAY_MICROSECONDS, vm.heap)
    }
}

/// Reads the single positional ordinal accepted by `date` and `datetime`.
pub(crate) fn ordinal(args: ArgValues, name: &str, vm: &mut VM<'_>) -> RunResult<i32> {
    let value = args.reject_kwargs(name, vm.heap)?.get_one_arg(name, vm.heap)?;
    defer_drop!(value, vm);
    c_int(value, vm)
}

/// Reads a C `int` using `PyLong_AsInt`'s overflow wording.
pub(crate) fn c_int(value: &Value, vm: &mut VM<'_>) -> RunResult<i32> {
    let number = value.as_int_with_overflow(vm, ExcType::overflow_c_int)?;
    i32::try_from(number).map_err(|_| ExcType::overflow_c_int())
}
