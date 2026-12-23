//! Python `strptime` parsing without Jiff's hour and leap-second normalization.

use ahash::AHashSet;
use jiff::{
    Span,
    civil::{Date as CivilDate, DateTime as CivilDateTime, Time as CivilTime, Weekday},
    fmt::strtime::BrokenDownTime,
};
use monty_types::{OsPolicy, ResourceTracker};

use crate::{
    exception_private::{ExcType, ExcTypeExt, RunError, RunResult},
    types::{date, str::StringRepr, timezone::tzname_string},
};

/// Parsed clock fields, retaining seconds 60 and 61 for `time.struct_time`.
/// `wall` caps those seconds at 59; datetime callers must reject them instead.
pub(crate) struct ParsedTime {
    pub wall: CivilDateTime,
    /// Weekday supplied by a format directive, if any.
    pub weekday: Option<Weekday>,
    pub second: i8,
    pub offset_seconds: Option<i32>,
}

/// Parses with Python's defaults, zone names and trailing-input diagnostics.
/// The field search is superlinear in the worst case, so it polls `tracker`'s clock.
pub(crate) fn parse(input: &str, format: &str, policy: &OsPolicy, tracker: &ResourceTracker) -> RunResult<ParsedTime> {
    let mismatch = || format_mismatch(input, format);
    let expanded = expand_format(format)?;
    let zones = if expanded.contains("%Z") {
        policy
            .timezone
            .constants(policy.datetime.read().map(|utc| i32::from(utc.year())))
    } else {
        None
    };
    let names = zones.map(|zones| {
        [zones.standard, zones.daylight_zone].map(|zone| tzname_string(zone.offset_seconds, zone.name.as_deref()))
    });
    let matched = match_fields(input, &expanded, names.as_ref(), tracker)?.ok_or_else(mismatch)?;
    if !matched.remaining.is_empty() {
        if matched.colon_offset && !matched.remaining.starts_with(':') {
            return Err(ExcType::value_error(format_args!(
                "Missing colon in %:z before '{}', got '{}'",
                matched.remaining, input
            )));
        }
        return Err(ExcType::value_error(format_args!(
            "unconverted data remains: {}",
            matched.remaining
        )));
    }
    if let Some(offset) = matched.inconsistent_offset {
        return Err(ExcType::value_error(format_args!("Inconsistent use of : in {offset}")));
    }
    let parsed = BrokenDownTime::parse(&matched.format, &matched.input).map_err(|_| mismatch())?;
    let hour = match matched.hour {
        Some(ClockHour::TwentyFour(hour)) => hour,
        Some(ClockHour::Twelve(hour)) => hour % 12 + if matched.pm { 12 } else { 0 },
        None => parsed.hour().unwrap_or(0),
    };
    let second = matched.second.or(parsed.second()).unwrap_or(0);
    let time = CivilTime::new(
        hour,
        matched.minute.or(parsed.minute()).unwrap_or(0),
        second.min(59),
        matched.nanosecond.or(parsed.subsec_nanosecond()).unwrap_or(0),
    )
    .expect("parser validates clock components");
    let weekday = parsed.weekday();
    Ok(ParsedTime {
        wall: parsed_date(parsed).ok_or_else(mismatch)??.to_datetime(time),
        weekday,
        second,
        offset_seconds: matched.offset_seconds,
    })
}

/// A format match with normalized literals in place of independently parsed fields.
#[derive(Default)]
struct MatchedFields<'a> {
    format: String,
    input: String,
    remaining: &'a str,
    hour: Option<ClockHour>,
    pm: bool,
    minute: Option<i8>,
    second: Option<i8>,
    /// `%f`, matched here because Jiff's fraction accepts nine digits to CPython's six.
    nanosecond: Option<i32>,
    offset_seconds: Option<i32>,
    colon_offset: bool,
    inconsistent_offset: Option<&'a str>,
}

/// The last hour directive wins; only a 12-hour value reads the meridiem.
enum ClockHour {
    TwentyFour(i8),
    Twelve(i8),
}

/// A tentative field match and the shorter numeric choice it can retry.
struct FieldMatch<'f> {
    before: &'f str,
    after: &'f str,
    field: char,
    input_start: usize,
    field_start: usize,
    len: usize,
    shorter: Option<usize>,
}

/// Matches raw clock and zone fields before Jiff normalizes their values.
/// Failed suffixes are memoized so ambiguous numeric fields cannot cause exponential retries;
/// the remaining search is still quadratic, so each step polls the clock.
fn match_fields<'a>(
    input: &'a str,
    mut format: &str,
    zones: Option<&[String; 2]>,
    tracker: &ResourceTracker,
) -> RunResult<Option<MatchedFields<'a>>> {
    let mut fields = Vec::new();
    let mut failed = AHashSet::default();
    let mut at = 0;
    for step in 0.. {
        tracker.check_time_every(step)?;
        if !failed.contains(&(format.len(), at)) {
            if let Some((before, field, after)) = split_field(format) {
                if let Ok((_, consumed)) = BrokenDownTime::parse_prefix(before, &input[at..])
                    && let Some((len, shorter)) = field_lengths(&input[at + consumed..], field, zones)
                {
                    fields.push(FieldMatch {
                        before,
                        after,
                        field,
                        input_start: at,
                        field_start: at + consumed,
                        len,
                        shorter,
                    });
                    at += consumed + len;
                    format = after;
                    continue;
                }
            } else if let Ok((_, consumed)) = BrokenDownTime::parse_prefix(format, &input[at..]) {
                return Ok(collect_fields(input, &fields, format, at, consumed));
            }
        }
        failed.insert((format.len(), at));
        let Some(next) = retry_field(&mut fields, &mut failed) else {
            return Ok(None);
        };
        (at, format) = next;
    }
    unreachable!("the search ends before `usize::MAX` steps")
}

/// Retries the nearest shorter field without recursion or copying partial buffers.
fn retry_field<'f>(
    fields: &mut Vec<FieldMatch<'f>>,
    failed: &mut AHashSet<(usize, usize)>,
) -> Option<(usize, &'f str)> {
    while let Some(mut field) = fields.pop() {
        if let Some(shorter) = field.shorter.take() {
            field.len = shorter;
            field.shorter = match field.field {
                'f' if shorter > 1 => Some(shorter - 1),
                'z' | 'q' if shorter > 0 => Some(0),
                _ => None,
            };
            let next = (field.field_start + shorter, field.after);
            fields.push(field);
            return Some(next);
        }
        failed.insert((field.before.len() + 2 + field.after.len(), field.input_start));
    }
    None
}

/// Returns the greedy token length and the first shorter numeric alternative.
fn field_lengths(input: &str, field: char, zones: Option<&[String; 2]>) -> Option<(usize, Option<usize>)> {
    let len = match field {
        'H' | 'I' | 'M' | 'S' => {
            let (_, len) = clock_number(input, field)?;
            let shorter = input
                .get(..1)
                .and_then(|prefix| clock_number(prefix, field))
                .map(|(_, shorter)| shorter)
                .filter(|shorter| *shorter < len);
            return Some((len, shorter));
        }
        'p' => {
            let meridiem = input.get(..2)?;
            if !meridiem.eq_ignore_ascii_case("am") && !meridiem.eq_ignore_ascii_case("pm") {
                return None;
            }
            2
        }
        // Up to six digits, retried one shorter at a time like CPython's regex.
        'f' => {
            let digits = input.bytes().take(6).take_while(u8::is_ascii_digit).count();
            return (digits > 0).then(|| (digits, (digits > 1).then(|| digits - 1)));
        }
        'Z' => zone_length(input, zones)?,
        'z' | 'q' => {
            let Some(token) = offset_at(input, field == 'q') else {
                return Some((0, None));
            };
            return Some((token.len, token.without_seconds.or(Some(0))));
        }
        _ => unreachable!("split_field only returns supported clock and zone fields"),
    };
    Some((len, None))
}

/// Builds normalized buffers only after the complete format has matched.
/// Literal placeholders keep neighboring fields and whitespace separate.
fn collect_fields<'a>(
    input: &'a str,
    fields: &[FieldMatch<'_>],
    tail: &str,
    at: usize,
    consumed: usize,
) -> Option<MatchedFields<'a>> {
    let mut matched = MatchedFields::default();
    for field in fields {
        matched.format.push_str(field.before);
        matched.input.push_str(&input[field.input_start..field.field_start]);
        let token = &input[field.field_start..field.field_start + field.len];
        match field.field {
            'H' | 'I' | 'M' | 'S' => {
                let (value, _) = clock_number(token, field.field)?;
                match field.field {
                    'H' => matched.hour = Some(ClockHour::TwentyFour(value)),
                    'I' => matched.hour = Some(ClockHour::Twelve(value)),
                    'M' => matched.minute = Some(value),
                    _ => matched.second = Some(value),
                }
            }
            'p' => matched.pm = token.eq_ignore_ascii_case("pm"),
            // Scale the one to six fraction digits to nanoseconds.
            'f' => {
                let digits: i32 = token.parse().ok()?;
                let scale = 10_i32.pow(u32::try_from(9 - token.len()).ok()?);
                matched.nanosecond = Some(digits * scale);
            }
            'Z' => {}
            'z' | 'q' => {
                if let Some(offset) = offset_at(token, field.field == 'q') {
                    matched.colon_offset |= field.field == 'q';
                    matched.offset_seconds = Some(offset.offset_seconds);
                    if !offset.colons_agree {
                        matched.inconsistent_offset = Some(token);
                    }
                }
            }
            _ => unreachable!("split_field only returns supported clock and zone fields"),
        }
        matched.format.push('@');
        matched.input.push('@');
    }
    matched.format.push_str(tail);
    matched.input.push_str(&input[at..at + consumed]);
    matched.remaining = &input[at + consumed..];
    Some(matched)
}

/// Finds the next clock or zone directive, skipping escaped percents.
fn split_field(format: &str) -> Option<(&str, char, &str)> {
    let mut chars = format.char_indices();
    while let Some((at, c)) = chars.next() {
        if c == '%' {
            let (_, field) = chars.next()?;
            if matches!(field, 'H' | 'I' | 'M' | 'S' | 'f' | 'p' | 'z' | 'q' | 'Z') {
                return Some((&format[..at], field, &format[at + 2..]));
            }
        }
    }
    None
}

/// Matches a clock field greedily; only hours allow a space-padded single digit.
fn clock_number(input: &str, field: char) -> Option<(i8, usize)> {
    let (low, high) = match field {
        'H' => (0, 23),
        'I' => (1, 12),
        'M' => (0, 59),
        _ => (0, 61),
    };
    let padded = matches!(field, 'H' | 'I') && input.starts_with(' ');
    let digits = &input[usize::from(padded)..];
    let first = i8::try_from(digits.as_bytes().first()?.checked_sub(b'0')?).ok()?;
    if first > 9 {
        return None;
    }
    if !padded && let Some(second) = digits.as_bytes().get(1).filter(|c| c.is_ascii_digit()) {
        let value = first * 10 + i8::try_from(second - b'0').ok()?;
        if (low..=high).contains(&value) {
            return Some((value, 2));
        }
    }
    (low..=high)
        .contains(&first)
        .then_some((first, 1 + usize::from(padded)))
}

/// Matches UTC/GMT or a session zone abbreviation without consuming a following literal.
fn zone_length(input: &str, zones: Option<&[String; 2]>) -> Option<usize> {
    [
        Some("UTC"),
        Some("GMT"),
        zones.map(|names| names[0].as_str()),
        zones.map(|names| names[1].as_str()),
    ]
    .into_iter()
    .flatten()
    .filter(|name| {
        !name.is_empty()
            && input
                .get(..name.len())
                .is_some_and(|prefix| prefix.eq_ignore_ascii_case(name))
    })
    .map(str::len)
    .max()
}

/// Expands clock aliases so their seconds and meridiem also use Python semantics.
/// Rejects directives outside CPython's `_strptime` table before passing them to Jiff.
fn expand_format(format: &str) -> RunResult<String> {
    let mut out = String::with_capacity(format.len());
    let mut rest = format;
    let mut has_year = false;
    let mut has_day = false;
    while let Some(at) = rest.find('%') {
        let (literal, directive) = rest.split_at(at);
        out.push_str(literal);
        let (end, key) = strptime_directive(directive);
        has_year |= matches!(key, "Y" | "y" | "G");
        has_day |= key == "d";
        match key {
            "" => return Err(ExcType::strptime_stray_percent(format)),
            "c" => out.push_str("%a %b %e %H:%M:%S %Y"),
            "D" | "x" => out.push_str("%m/%d/%y"),
            "F" => out.push_str("%Y-%m-%d"),
            ":z" => out.push_str("%q"),
            "X" | "T" => out.push_str("%H:%M:%S"),
            "r" => out.push_str("%I:%M:%S %p"),
            "R" => out.push_str("%H:%M"),
            _ if is_strptime_directive(key) => {
                out.push('%');
                out.push_str(key);
            }
            _ => return Err(ExcType::strptime_bad_directive(key, format)),
        }
        rest = &directive[end..];
    }
    if has_day && !has_year {
        return Err(ExcType::value_error(
            "Day of month directive '%d' may not be used without a year directive. Parsing dates involving a day of \
             month without a year is ambiguous and fails to parse leap day. Add a year to the input and format. See \
             https://github.com/python/cpython/issues/70647.",
        ));
    }
    out.push_str(rest);
    Ok(out)
}

/// Splits a `%` directive per CPython's `%[-_0^#]*[0-9]*([OE]?.?)`, returning its byte
/// length and the `[OE]?.?` key CPython looks up; a whitespace conversion is left out.
fn strptime_directive(directive: &str) -> (usize, &str) {
    let flags = directive[1..]
        .find(|c: char| !matches!(c, '-' | '_' | '0' | '^' | '#') && !c.is_ascii_digit())
        .map_or(directive.len(), |at| 1 + at);
    let key = &directive[flags..];
    if key.starts_with(":z") {
        return (flags + 2, &directive[1..flags + 2]);
    }
    let modifier = usize::from(key.starts_with(['O', 'E']));
    let conversion = key[modifier..]
        .chars()
        .next()
        .filter(|c| !c.is_whitespace())
        .map_or(0, char::len_utf8);
    let end = flags + modifier + conversion;
    (end, &directive[1..end])
}

/// Whether CPython's `_strptime` table has `key`, including its `O` locale forms.
fn is_strptime_directive(key: &str) -> bool {
    let mut chars = key.chars();
    match (chars.next(), chars.next(), chars.next()) {
        (Some(c), None, _) => "%ABGHIMPRSTUVWXYZabcdefjklmpruwxyz".contains(c),
        (Some('O'), Some(c), None) => "CHIMSdempwy".contains(c),
        _ => false,
    }
}

/// Python's generic error for an input whose format did not match.
fn format_mismatch(input: &str, format: &str) -> RunError {
    ExcType::value_error(format_args!(
        "time data {} does not match format {}",
        StringRepr(input),
        StringRepr(format)
    ))
}

/// Rejects incomplete or conflicting ISO week directives in CPython's order.
fn check_iso_week(parsed: &BrokenDownTime) -> RunResult<()> {
    let has_week = parsed.iso_week().is_some();
    let has_weekday = parsed.weekday().is_some();
    let message = if parsed.iso_week_year().is_some() {
        if parsed.day_of_year().is_some() {
            "Day of the year directive '%j' is not compatible with ISO year directive '%G'. Use '%Y' instead."
        } else if !has_week || !has_weekday {
            "ISO year directive '%G' must be used with the ISO week directive '%V' and a weekday directive \
             ('%A', '%a', '%w', or '%u')."
        } else {
            return Ok(());
        }
    } else if !has_week {
        return Ok(());
    } else if parsed.year().is_none() || !has_weekday {
        "ISO week directive '%V' must be used with the ISO year directive '%G' and a weekday directive \
         ('%A', '%a', '%w', or '%u')."
    } else {
        "ISO week directive '%V' is incompatible with the year directive '%Y'. Use the ISO year '%G' instead."
    };
    Err(ExcType::value_error(message))
}

/// Supplies missing date fields without masking ordinal or week dates.
/// As in CPython, `%j` wins over month and day and counts on past the year's end.
fn parsed_date(mut parsed: BrokenDownTime) -> Option<RunResult<CivilDate>> {
    if let Err(err) = check_iso_week(&parsed) {
        return Some(Err(err));
    }
    let year = parsed.year().unwrap_or(1900);
    let has_week_date = parsed.iso_week_year().is_some()
        || (parsed.weekday().is_some()
            && (parsed.sunday_based_week().is_some() || parsed.monday_based_week().is_some()));
    if let Some(day) = parsed.day_of_year() {
        let first = CivilDate::new(year, 1, 1).ok()?;
        Some(Ok(first.checked_add(Span::new().days(day - 1)).ok()?))
    } else if has_week_date {
        parsed.set_year(Some(year)).ok()?;
        Some(Ok(parsed.to_date().ok()?))
    } else {
        Some(
            // drop-lint: ignore call std::result::Result<types::date::Date, exception_private::RunError> --
            // TODO: triage
            date::from_ymd(
                i32::from(year),
                i32::from(parsed.month().unwrap_or(1)),
                i32::from(parsed.day().unwrap_or(1)),
            )
            .map(|date| date.0),
        )
    }
}

/// A `%z` token, with separator validation deferred until the entire input matches.
struct ZoneToken {
    offset_seconds: i32,
    len: usize,
    colons_agree: bool,
    /// Shorter match to retry when the suffix needs the optional seconds.
    without_seconds: Option<usize>,
}

/// Matches whole-second offsets; fractional offsets remain unsupported.
fn offset_at(input: &str, require_colons: bool) -> Option<ZoneToken> {
    let bytes = input.as_bytes();
    if bytes.first() == Some(&b'Z') {
        return Some(ZoneToken {
            offset_seconds: 0,
            len: 1,
            colons_agree: true,
            without_seconds: None,
        });
    }
    let sign = match bytes.first()? {
        b'+' => 1,
        b'-' => -1,
        _ => return None,
    };
    let (hours, at) = two_digits(bytes, 1)?;
    let minute_colon = bytes.get(at) == Some(&b':');
    if require_colons && !minute_colon {
        return None;
    }
    let (minutes, minute_end) = colon_pair(bytes, at)?;
    if minutes > 59 {
        return None;
    }
    let second_colon = bytes.get(minute_end) == Some(&b':');
    let (seconds, len, colons_agree) = match colon_pair(bytes, minute_end) {
        Some((seconds, next)) if seconds <= 59 && (!require_colons || second_colon) => {
            (seconds, next, second_colon == minute_colon)
        }
        _ => (0, minute_end, true),
    };
    Some(ZoneToken {
        offset_seconds: sign * i32::try_from(hours * 3600 + minutes * 60 + seconds).ok()?,
        len,
        colons_agree,
        without_seconds: (len != minute_end).then_some(minute_end),
    })
}

/// Reads two ASCII decimal digits and the index just past them.
fn two_digits(bytes: &[u8], at: usize) -> Option<(u32, usize)> {
    let pair = bytes.get(at..at.checked_add(2)?)?;
    pair.iter()
        .all(u8::is_ascii_digit)
        .then(|| (u32::from(pair[0] - b'0') * 10 + u32::from(pair[1] - b'0'), at + 2))
}

/// Reads the optional colon and digit pair separating offset components.
fn colon_pair(bytes: &[u8], at: usize) -> Option<(u32, usize)> {
    two_digits(bytes, if bytes.get(at) == Some(&b':') { at + 1 } else { at })
}
