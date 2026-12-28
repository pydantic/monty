# /// monty
# call-external = true
# ///

import datetime
import sys

_monty = 'Monty' in sys.version

# === now/today from deterministic OS callback ===
today = datetime.date.today()
assert isinstance(today, datetime.date)

now_local = datetime.datetime.now()
assert isinstance(now_local, datetime.datetime)
assert now_local.tzinfo is None
assert str(now_local).startswith(str(today))

now_utc = datetime.datetime.now(datetime.timezone.utc)
assert now_utc.tzinfo is datetime.timezone.utc

plus_two = datetime.timezone(datetime.timedelta(hours=2))
now_plus_two = datetime.datetime.now(plus_two)
assert now_plus_two.tzinfo == plus_two
named_plus_two = datetime.timezone(datetime.timedelta(hours=2), 'PLUS2')
now_named_plus_two = datetime.datetime.now(named_plus_two)
assert now_named_plus_two.tzinfo == named_plus_two

# === repr/str parity ===
assert repr(datetime.date(2024, 1, 15)) == 'datetime.date(2024, 1, 15)'
assert str(datetime.date(2024, 1, 15)) == '2024-01-15'
assert repr(datetime.datetime(2024, 1, 15, 10, 30)) == 'datetime.datetime(2024, 1, 15, 10, 30)'
assert str(datetime.datetime(2024, 1, 15, 10, 30)) == '2024-01-15 10:30:00'
assert repr(datetime.timedelta(days=1, seconds=3600)) == 'datetime.timedelta(days=1, seconds=3600)'
assert str(datetime.timedelta(days=1, seconds=3600)) == '1 day, 1:00:00'
assert repr(datetime.timezone.utc) == 'datetime.timezone.utc'
assert datetime.timezone.utc is datetime.timezone.utc
assert datetime.timezone(datetime.timedelta(0)) is datetime.timezone.utc
# Explicit `None` for the name argument differs from omitting it: CPython
# raises `TypeError` while `timezone(td)` succeeds.
try:
    datetime.timezone(datetime.timedelta(0), None)
    assert False, 'timezone(td, None) should raise TypeError'
except TypeError as e:
    assert str(e) == "timezone() argument 'name' must be str, not None", f'timezone explicit None name: {e}'
assert (
    repr(datetime.timezone(datetime.timedelta(seconds=3600))) == 'datetime.timezone(datetime.timedelta(seconds=3600))'
)
assert str(datetime.timezone(datetime.timedelta(seconds=61))) == 'UTC+00:01:01'
assert (
    repr(datetime.timezone(datetime.timedelta(seconds=-1)))
    == 'datetime.timezone(datetime.timedelta(days=-1, seconds=86399))'
)
assert (
    repr(datetime.timezone(datetime.timedelta(hours=1), 'A'))
    == "datetime.timezone(datetime.timedelta(seconds=3600), 'A')"
)
assert str(datetime.datetime(2024, 1, 1, tzinfo=datetime.timezone(datetime.timedelta(seconds=61)))) == (
    '2024-01-01 00:00:00+00:01:01'
)
assert repr(datetime.datetime(2024, 1, 1, tzinfo=datetime.timezone(datetime.timedelta(seconds=-1)))) == (
    'datetime.datetime(2024, 1, 1, 0, 0, tzinfo=datetime.timezone(datetime.timedelta(days=-1, seconds=86399)))'
)
named_tz = datetime.timezone(datetime.timedelta(hours=1), 'X')
named_dt = datetime.datetime(2024, 1, 1, tzinfo=named_tz)
assert repr(named_dt) == (
    "datetime.datetime(2024, 1, 1, 0, 0, tzinfo=datetime.timezone(datetime.timedelta(seconds=3600), 'X'))"
)
assert repr(named_dt.tzinfo) == "datetime.timezone(datetime.timedelta(seconds=3600), 'X')"

# === tzinfo identity semantics ===
identity_tz = datetime.timezone(datetime.timedelta(hours=1), 'IDENTITY')
identity_dt = datetime.datetime(2024, 1, 1, 12, 0, 0, tzinfo=identity_tz)
assert identity_dt.tzinfo is identity_tz
assert identity_dt.tzinfo is identity_dt.tzinfo
assert (identity_dt + datetime.timedelta(seconds=1)).tzinfo is identity_tz

# === arithmetic ===
assert datetime.date(2024, 1, 10) + datetime.timedelta(days=5) == datetime.date(2024, 1, 15)
assert datetime.date(2024, 1, 10) - datetime.timedelta(days=5) == datetime.date(2024, 1, 5)
assert datetime.date(2024, 1, 10) - datetime.date(2024, 1, 1) == datetime.timedelta(days=9)

base_dt = datetime.datetime(2024, 1, 10, 12, 0, 0)
assert base_dt + datetime.timedelta(hours=2) == datetime.datetime(2024, 1, 10, 14, 0, 0)
assert base_dt - datetime.timedelta(hours=2) == datetime.datetime(2024, 1, 10, 10, 0, 0)
assert datetime.datetime(2024, 1, 10, 12, 0, 0) - datetime.datetime(2024, 1, 10, 11, 0, 0) == datetime.timedelta(
    hours=1
)

assert datetime.timedelta(days=1, seconds=10) + datetime.timedelta(seconds=5) == datetime.timedelta(days=1, seconds=15)
assert datetime.timedelta(days=1, seconds=10) - datetime.timedelta(seconds=5) == datetime.timedelta(days=1, seconds=5)
assert -datetime.timedelta(days=1, seconds=30) == datetime.timedelta(days=-2, seconds=86370)
assert -datetime.timedelta(0) == datetime.timedelta(0)
assert -datetime.timedelta(days=-1) == datetime.timedelta(days=1)
assert datetime.timedelta(hours=1, minutes=30).total_seconds() == 5400.0

# === arithmetic past the supported range raises OverflowError ===
day = datetime.timedelta(days=1)
tick = datetime.timedelta(microseconds=1)
for compute, message in [
    (lambda: datetime.date(9999, 12, 31) + day, 'date value out of range'),
    (lambda: day + datetime.date(9999, 12, 31), 'date value out of range'),
    (lambda: datetime.date(1, 1, 1) - day, 'date value out of range'),
    (lambda: datetime.date(2020, 1, 1) - datetime.timedelta(days=999999999), 'date value out of range'),
    (lambda: datetime.datetime(9999, 12, 31, 23, 59, 59, 999999) + tick, 'date value out of range'),
    (lambda: tick + datetime.datetime(9999, 12, 31, 23, 59, 59, 999999), 'date value out of range'),
    (lambda: datetime.datetime(1, 1, 1) - tick, 'date value out of range'),
    (lambda: datetime.datetime(2020, 1, 1) - datetime.timedelta.max, 'date value out of range'),
    (lambda: datetime.datetime(9999, 12, 31, 23, tzinfo=datetime.timezone.utc) + day, 'date value out of range'),
    (lambda: datetime.timedelta.max + tick, 'days=1000000000; must have magnitude <= 999999999'),
    (lambda: datetime.timedelta.min - tick, 'days=-1000000000; must have magnitude <= 999999999'),
    # A day count that still fits a C int reports the timedelta range check...
    (lambda: day * (2**31 - 1), 'days=2147483647; must have magnitude <= 999999999'),
    (lambda: day * -(2**31), 'days=-2147483648; must have magnitude <= 999999999'),
    (lambda: datetime.timedelta(days=2**31 - 1), 'days=2147483647; must have magnitude <= 999999999'),
    # ...and one past it fails CPython's conversion to C int first.
    (lambda: day * 2**31, 'Python int too large to convert to C int'),
    (lambda: day * -(2**31 + 1), 'Python int too large to convert to C int'),
    (lambda: day * 10**10, 'Python int too large to convert to C int'),
    (lambda: datetime.timedelta.max * 2**62, 'Python int too large to convert to C int'),
    (lambda: datetime.timedelta(days=2**31), 'Python int too large to convert to C int'),
    (lambda: datetime.timedelta(days=-(2**31) - 1), 'Python int too large to convert to C int'),
    (lambda: datetime.timedelta(seconds=86400 * 2**31), 'Python int too large to convert to C int'),
    (lambda: datetime.timedelta(weeks=2**40), 'Python int too large to convert to C int'),
]:
    try:
        compute()
        assert False, 'expected OverflowError'
    except OverflowError as e:
        assert str(e) == message

# === aware/naive comparison and subtraction rules ===
aware = datetime.datetime(2024, 1, 1, 12, 0, 0, tzinfo=datetime.timezone.utc)
naive = datetime.datetime(2024, 1, 1, 12, 0, 0)

assert (aware == naive) is False
assert (aware != naive) is True
assert datetime.datetime(2024, 1, 1, 12, 0, tzinfo=datetime.timezone.utc) == datetime.datetime(
    2024, 1, 1, 13, 0, tzinfo=datetime.timezone(datetime.timedelta(hours=1))
)

try:
    aware < naive
    assert False, 'aware < naive should raise TypeError'
except TypeError as e:
    assert str(e) == "can't compare offset-naive and offset-aware datetimes"

try:
    1 > 'x'
    assert False, 'int > str should raise TypeError'
except TypeError as e:
    assert str(e) == "'>' not supported between instances of 'int' and 'str'"

# TODO(datetime): restore once subtraction errors match CPython.
# try:
#     aware - naive
#     assert False, 'aware - naive should raise TypeError'
# except TypeError as e:
#     assert str(e) == "can't subtract offset-naive and offset-aware datetimes", (
#         'aware/naive subtraction message should match CPython'
#     )

# === astimezone between fixed offsets ===
# conversions to an explicit zone need no local zone, so they agree on any host
_eet = datetime.timezone(datetime.timedelta(hours=2), 'EET')
_aware = datetime.datetime(2024, 6, 15, 12, 30, 5, 123456, tzinfo=_eet)
assert repr(_aware.astimezone(datetime.timezone.utc)) == (
    'datetime.datetime(2024, 6, 15, 10, 30, 5, 123456, tzinfo=datetime.timezone.utc)'
)
assert repr(_aware.astimezone(tz=datetime.timezone(datetime.timedelta(hours=-5)))) == (
    'datetime.datetime(2024, 6, 15, 5, 30, 5, 123456, tzinfo=datetime.timezone(datetime.timedelta(days=-1, seconds=68400)))'
)
_target = datetime.timezone(datetime.timedelta(hours=1), 'X')
assert _aware.astimezone(_target).tzinfo is _target
assert _aware.astimezone(_target) == _aware
assert _aware.astimezone(_target).tzname() == 'X'
# the sandbox zone is fixed, so a naive value converts without raising and comes back aware;
# what that zone actually is belongs in datetime__zone_default.py, which skips CPython
# on Windows because the harness cannot set its zone there
_local = datetime.datetime(2024, 6, 15, 12, 30).astimezone()
assert _local.tzinfo is not None
assert _local.utcoffset() is not None
assert datetime.datetime(2024, 6, 15, 12, 30).astimezone(datetime.timezone.utc).tzinfo is datetime.timezone.utc
# the same day near the year boundary needs the date to roll with the offset
assert repr(datetime.datetime(2024, 1, 1, 1, 0, tzinfo=_eet).astimezone(datetime.timezone.utc)) == (
    'datetime.datetime(2023, 12, 31, 23, 0, tzinfo=datetime.timezone.utc)'
)
# CPython forms `self - utcoffset()` first, so an out-of-range UTC intermediate raises even when the result fits
try:
    datetime.datetime(1, 1, 1, tzinfo=_eet).astimezone(datetime.timezone(datetime.timedelta(hours=3)))
    assert False, 'astimezone with a year-0 UTC intermediate should raise OverflowError'
except OverflowError as e:
    assert str(e) == 'date value out of range'
try:
    datetime.datetime(9999, 12, 31, 23, tzinfo=datetime.timezone(datetime.timedelta(hours=-2))).astimezone(
        datetime.timezone(datetime.timedelta(hours=-3))
    )
    assert False, 'astimezone with a year-10000 UTC intermediate should raise OverflowError'
except OverflowError as e:
    assert str(e) == 'date value out of range'
try:
    _aware.astimezone(1)
    assert False, 'astimezone(1) should raise TypeError'
except TypeError as e:
    assert str(e) == "tzinfo argument must be None or of a tzinfo subclass, not type 'int'"
try:
    _aware.astimezone(datetime.timezone.utc, datetime.timezone.utc)
    assert False, 'astimezone with two positionals should raise TypeError'
except TypeError as e:
    assert str(e) == 'astimezone() takes at most 1 argument (2 given)'
try:
    _aware.astimezone(tz=datetime.timezone.utc, x=1)
    assert False, 'astimezone with an unknown kwarg should raise TypeError'
except TypeError as e:
    assert str(e) == 'astimezone() takes at most 1 keyword argument (2 given)'

# === timezone validations and constant ===
assert datetime.timezone.utc == datetime.timezone(datetime.timedelta(0))
# TODO(timezone): add a GC-stability regression ensuring `timezone.utc` identity
# persists after allocation/collection cycles.
assert datetime.timezone(offset=datetime.timedelta(hours=1)) == datetime.timezone(datetime.timedelta(hours=1))
assert datetime.timezone(datetime.timedelta(hours=1), name='A') == datetime.timezone(datetime.timedelta(hours=1), 'A')
assert datetime.timezone(datetime.timedelta(hours=1), 'A') == datetime.timezone(datetime.timedelta(hours=1), 'B')
assert hash(datetime.timezone(datetime.timedelta(hours=1), 'A')) == hash(
    datetime.timezone(datetime.timedelta(hours=1), 'B')
)
assert repr(datetime.timezone(datetime.timedelta(seconds=1))) == 'datetime.timezone(datetime.timedelta(seconds=1))'

try:
    datetime.timezone(datetime.timedelta(hours=24))
    assert False, 'timezone offset at 24 hours should raise ValueError'
except ValueError as e:
    assert str(e) == (
        'offset must be a timedelta strictly between -timedelta(hours=24) and timedelta(hours=24), '
        'not datetime.timedelta(days=1)'
    )

# === duplicate argument bindings ===
try:
    datetime.datetime(2024, 1, 1, 1, hour=2)
    assert False, 'datetime constructor should reject positional+keyword duplicate hour'
except TypeError as e:
    assert str(e) == "argument for datetime() given by name ('hour') and position (4)"

try:
    datetime.datetime(2024, 1, 1, 0, 0, 0, 0, datetime.timezone.utc, tzinfo=datetime.timezone.utc)
    assert False, 'datetime constructor should reject positional+keyword duplicate tzinfo'
except TypeError as e:
    assert str(e) == "argument for datetime() given by name ('tzinfo') and position (8)"

try:
    datetime.timezone(datetime.timedelta(hours=1), offset=datetime.timedelta(hours=1))
    assert False, 'timezone constructor should reject positional+keyword duplicate offset'
except TypeError as e:
    assert str(e) == "argument for timezone() given by name ('offset') and position (1)"

try:
    datetime.timezone(datetime.timedelta(hours=1), 'A', name='B')
    assert False, 'timezone constructor should reject 3 arguments even when name is also provided by keyword'
except TypeError as e:
    assert str(e) == 'timezone() takes at most 2 arguments (3 given)', f'timezone 3-arg error: {e}'

# === constructor fields outside the C int range ===
for constructor in (datetime.date, datetime.datetime):
    for year in (2**40, -(2**40), 2**100):
        try:
            constructor(year, 1, 1)
            assert False, 'year outside C int should raise OverflowError'
        except OverflowError as e:
            assert str(e) == 'Python int too large to convert to C int'

# === fold range and validation order ===
for invalid_fold in (-1, 2):
    try:
        datetime.datetime(2020, 1, 1, tzinfo=datetime.timezone.utc, fold=invalid_fold)
        assert False, 'fold outside 0..1 should raise ValueError'
    except ValueError as e:
        assert str(e) == f'fold must be either 0 or 1, not {invalid_fold}'

for month, hour, tzinfo, message in [
    (13, 24, None, 'month must be in 1..12, not 13'),
    (1, 24, None, 'hour must be in 0..23, not 24'),
    (1, 0, 1, 'fold must be either 0 or 1, not 2'),
]:
    try:
        datetime.datetime(2020, month, 1, hour=hour, tzinfo=tzinfo, fold=2)
        assert False, 'expected invalid constructor arguments to raise ValueError'
    except ValueError as e:
        assert str(e) == message

try:
    datetime.timedelta(days=2**70)
    assert False, 'timedelta days beyond i64 should raise OverflowError'
except OverflowError as e:
    assert str(e) == 'Python int too large to convert to C int', f'timedelta days big-int: {e}'

try:
    datetime.timedelta(weeks=2**100)
    assert False, 'timedelta weeks beyond i64 should raise OverflowError'
except OverflowError as e:
    assert str(e) == 'Python int too large to convert to C int', f'timedelta weeks big-int: {e}'

# TODO(datetime): restore once overflow paths are finalized without VM-specific binary fallback branches.
# try:
#     datetime.date(1, 1, 1) - datetime.timedelta(days=1)
#     assert False, 'date underflow should raise OverflowError'
# except OverflowError as e:
#     assert str(e) == 'date value out of range', 'date underflow should match CPython overflow message'
#
# try:
#     datetime.datetime(9999, 12, 31, 23, 59, 59, 999999) + datetime.timedelta(microseconds=1)
#     assert False, 'datetime overflow should raise OverflowError'
# except OverflowError as e:
#     assert str(e) == 'date value out of range', 'datetime overflow should match CPython overflow message'
#
# try:
#     datetime.timedelta(days=999999999) + datetime.timedelta(days=1)
#     assert False, 'timedelta addition overflow should raise OverflowError'
# except OverflowError as e:
#     assert str(e) == 'days=1000000000; must have magnitude <= 999999999', (
#         'timedelta overflow should report the overflowing days value'
#     )

# === attribute access ===

d = datetime.date(2024, 2, 29)
assert d.year == 2024
assert d.month == 2
assert d.day == 29

d_boundary = datetime.date(1, 1, 1)
assert d_boundary.year == 1
assert d_boundary.month == 1
assert d_boundary.day == 1

d_max = datetime.date(9999, 12, 31)
assert d_max.year == 9999
assert d_max.month == 12
assert d_max.day == 31

dt = datetime.datetime(2024, 6, 15, 14, 30, 45, 123456)
assert dt.year == 2024
assert dt.month == 6
assert dt.day == 15
assert dt.hour == 14
assert dt.minute == 30
assert dt.second == 45
assert dt.microsecond == 123456

dt_zero = datetime.datetime(2024, 1, 1, 0, 0, 0, 0)
assert dt_zero.hour == 0
assert dt_zero.microsecond == 0

td = datetime.timedelta(days=5, seconds=3600, microseconds=500)
assert td.days == 5
assert td.seconds == 3600
assert td.microseconds == 500

td_zero = datetime.timedelta(0)
assert td_zero.days == 0
assert td_zero.seconds == 0
assert td_zero.microseconds == 0

td_neg = datetime.timedelta(days=-1)
assert td_neg.days == -1
assert td_neg.seconds == 0
assert td_neg.microseconds == 0

td_mixed_neg = datetime.timedelta(seconds=-1)
assert td_mixed_neg.days == -1
assert td_mixed_neg.seconds == 86399
assert td_mixed_neg.microseconds == 0

# === edge cases: repr and str ===

assert repr(datetime.timedelta(0)) == 'datetime.timedelta(0)'
assert str(datetime.timedelta(0)) == '0:00:00'
assert str(datetime.timedelta(days=-1)) == '-1 day, 0:00:00'
assert str(datetime.timedelta(days=1)) == '1 day, 0:00:00'
assert str(datetime.timedelta(days=2)) == '2 days, 0:00:00'
assert repr(datetime.date(2024, 2, 29)) == 'datetime.date(2024, 2, 29)'
assert str(datetime.date(1, 1, 1)) == '0001-01-01'
assert str(datetime.date(9999, 12, 31)) == '9999-12-31'

# === error messages should match CPython 3.14 ===

try:
    datetime.date(10000, 1, 1)
    assert False, 'year OOB should raise ValueError'
except ValueError as e:
    assert str(e) == 'year must be in 1..9999, not 10000', f'year OOB message: {e}'

try:
    datetime.date(0, 1, 1)
    assert False, 'year 0 should raise ValueError'
except ValueError as e:
    assert str(e) == 'year must be in 1..9999, not 0', f'year 0 message: {e}'

try:
    datetime.date(2024, 13, 1)
    assert False, 'month OOB should raise ValueError'
except ValueError as e:
    assert str(e) == 'month must be in 1..12, not 13', f'month OOB message: {e}'

try:
    datetime.date(2024, 0, 1)
    assert False, 'month 0 should raise ValueError'
except ValueError as e:
    assert str(e) == 'month must be in 1..12, not 0', f'month 0 message: {e}'

try:
    datetime.date(2024, 2, 30)
    assert False, 'day OOB should raise ValueError'
except ValueError as e:
    assert str(e) == 'day 30 must be in range 1..29 for month 2 in year 2024', f'day OOB message: {e}'

try:
    datetime.date(2024, 1, 0)
    assert False, 'day 0 should raise ValueError'
except ValueError as e:
    assert str(e) == 'day 0 must be in range 1..31 for month 1 in year 2024', f'day 0 message: {e}'

try:
    datetime.datetime(2024, 1, 1, 25)
    assert False, 'hour OOB should raise ValueError'
except ValueError as e:
    assert str(e) == 'hour must be in 0..23, not 25', f'hour OOB message: {e}'

try:
    datetime.datetime(2024, 1, 1, 0, 60)
    assert False, 'minute OOB should raise ValueError'
except ValueError as e:
    assert str(e) == 'minute must be in 0..59, not 60', f'minute OOB message: {e}'

try:
    datetime.datetime(2024, 1, 1, 0, 0, 60)
    assert False, 'second OOB should raise ValueError'
except ValueError as e:
    assert str(e) == 'second must be in 0..59, not 60', f'second OOB message: {e}'

try:
    datetime.datetime(2024, 1, 1, 0, 0, 0, 1000000)
    assert False, 'microsecond OOB should raise ValueError'
except ValueError as e:
    assert str(e) == 'microsecond must be in 0..999999, not 1000000', f'microsecond OOB message: {e}'

# === timedelta truthiness ===

assert not datetime.timedelta(0), 'timedelta(0) should be falsy'
assert datetime.timedelta(seconds=1)
assert datetime.timedelta(days=-1)

# === isinstance subclass: datetime is a subclass of date ===

assert isinstance(datetime.datetime(2024, 1, 1, 0, 0), datetime.date)
assert not isinstance(datetime.date(2024, 1, 1), datetime.datetime), 'date should NOT be instance of datetime'

# === isoformat ===

assert datetime.date(2024, 1, 15).isoformat() == '2024-01-15'
assert datetime.datetime(2024, 1, 15, 10, 30).isoformat() == '2024-01-15T10:30:00'
assert datetime.datetime(2024, 1, 15, 10, 30, 0, 123456).isoformat() == '2024-01-15T10:30:00.123456'
utc_iso = datetime.datetime(2024, 1, 15, 10, 30, tzinfo=datetime.timezone.utc)
assert utc_iso.isoformat() == '2024-01-15T10:30:00+00:00'

# `sep` is any single character, `timespec` the clock precision; both are
# positional-or-keyword and the offset is appended whatever the precision.
_iso = datetime.datetime(2020, 1, 2, 3, 4, 5, 678901, tzinfo=datetime.timezone(datetime.timedelta(hours=1)))
assert _iso.isoformat(' ') == '2020-01-02 03:04:05.678901+01:00'
assert _iso.isoformat('\u65e5') == '2020-01-02\u65e503:04:05.678901+01:00'
assert _iso.isoformat('T', 'hours') == '2020-01-02T03+01:00'
assert _iso.isoformat('T', 'milliseconds') == '2020-01-02T03:04:05.678+01:00'
assert _iso.isoformat(sep='_', timespec='minutes') == '2020-01-02_03:04+01:00'
assert datetime.datetime(2020, 1, 2, 3, 4, 5).isoformat(' ', 'milliseconds') == '2020-01-02 03:04:05.000'

try:
    _iso.isoformat('T', 'bogus')
    assert False, 'expected ValueError'
except ValueError as e:
    assert str(e) == 'Unknown timespec value'

for _args, _kwargs, _msg in [
    ((5,), {}, "isoformat() argument 'sep' must be a unicode character, not int"),
    ((None,), {}, "isoformat() argument 'sep' must be a unicode character, not None"),
    (('TT',), {}, "isoformat(): argument 'sep' must be a unicode character, not a string of length 2"),
    (('T', 5), {}, "isoformat() argument 'timespec' must be str, not int"),
    (('T', 'minutes', 'x'), {}, 'isoformat() takes at most 2 arguments (3 given)'),
    # a duplicate counts towards the total rather than reporting the conflict
    (('T',), {'timespec': 'minutes', 'sep': 'x'}, 'isoformat() takes at most 2 arguments (3 given)'),
    ((), {'bogus': 1}, "isoformat() got an unexpected keyword argument 'bogus'"),
]:
    try:
        _iso.isoformat(*_args, **_kwargs)
        assert False, 'expected TypeError'
    except TypeError as e:
        assert str(e) == _msg

# NOTE: strftime and f-string/format formatting tests live in datetime__format.py.

# === replace ===

assert datetime.date(2024, 6, 15).replace(month=1) == datetime.date(2024, 1, 15)
assert datetime.date(2024, 6, 15).replace(year=2025, day=1) == datetime.date(2025, 6, 1)
assert datetime.datetime(2024, 6, 15, 10, 30).replace(hour=0, minute=0) == datetime.datetime(2024, 6, 15, 0, 0)
assert datetime.datetime(2024, 6, 15, 10, 30).replace(tzinfo=datetime.timezone.utc) == datetime.datetime(
    2024, 6, 15, 10, 30, tzinfo=datetime.timezone.utc
)
# a zone built in the call is held by nothing else, so the new datetime has to
# take its reference before the argument is released
assert datetime.datetime(2024, 6, 15, 10, 30).replace(
    tzinfo=datetime.timezone(datetime.timedelta(hours=4))
) == datetime.datetime(2024, 6, 15, 10, 30, tzinfo=datetime.timezone(datetime.timedelta(hours=4)))
assert (
    repr(datetime.datetime(2024, 6, 15, 10, 30).replace(tzinfo=datetime.timezone(datetime.timedelta(hours=-4), 'Q')))
    == "datetime.datetime(2024, 6, 15, 10, 30, tzinfo=datetime.timezone(datetime.timedelta(days=-1, seconds=72000), 'Q'))"
)

# === weekday / isoweekday ===

assert datetime.date(2024, 6, 15).weekday() == 5
assert datetime.date(2024, 6, 15).isoweekday() == 6
assert datetime.date(2024, 6, 10).weekday() == 0
assert datetime.date(2024, 6, 10).isoweekday() == 1
assert datetime.datetime(2024, 6, 15, 12, 0).weekday() == 5

# === date.ctime / datetime.ctime ===
assert datetime.date(2024, 1, 1).ctime() == 'Mon Jan  1 00:00:00 2024'
assert datetime.date(2024, 6, 15).ctime() == 'Sat Jun 15 00:00:00 2024'
assert datetime.date(1, 1, 1).ctime() == 'Mon Jan  1 00:00:00 0001'
assert datetime.datetime(2024, 12, 25, 5, 6, 7, 999999).ctime() == 'Wed Dec 25 05:06:07 2024'
# The zone is ignored, and `date.ctime` reads only the date of a datetime.
_plus_five = datetime.timezone(datetime.timedelta(hours=5))
assert datetime.datetime(2024, 3, 10, 23, 59, 59, tzinfo=_plus_five).ctime() == 'Sun Mar 10 23:59:59 2024'
assert datetime.date.ctime(datetime.datetime(2024, 1, 1, 5, 6, 7)) == 'Mon Jan  1 00:00:00 2024'
for compute, message in [
    (lambda: datetime.date(2024, 1, 1).ctime(1), 'date.ctime() takes no arguments (1 given)'),
    (lambda: datetime.datetime(2024, 1, 1).ctime(1), 'datetime.ctime() takes no arguments (1 given)'),
    (lambda: datetime.date(2024, 1, 1).ctime(x=1), 'date.ctime() takes no keyword arguments'),
]:
    try:
        compute()
        assert False, 'expected TypeError'
    except TypeError as e:
        assert str(e) == message

# === date.timetuple / datetime.timetuple ===

tt = datetime.date(2024, 2, 29).timetuple()
assert tt[:9] == (2024, 2, 29, 0, 0, 0, 3, 60, -1)
assert (tt.tm_year, tt.tm_mon, tt.tm_mday, tt.tm_wday, tt.tm_yday, tt.tm_isdst) == (2024, 2, 29, 3, 60, -1)
assert tt.tm_gmtoff is None
assert tt.tm_zone is None
assert datetime.date(1, 1, 1).timetuple()[:9] == (1, 1, 1, 0, 0, 0, 0, 1, -1)
assert datetime.date(9999, 12, 31).timetuple().tm_yday == 365
aware = datetime.datetime(2024, 2, 29, 13, 45, 7, 999, tzinfo=datetime.timezone(datetime.timedelta(hours=5), 'X'))
assert aware.timetuple()[:9] == (2024, 2, 29, 13, 45, 7, 3, 60, -1)
assert aware.timetuple().tm_zone is None
assert datetime.datetime(2024, 12, 31, 23, 59, 59).timetuple()[:9] == (2024, 12, 31, 23, 59, 59, 1, 366, -1)
assert datetime.date.timetuple(datetime.datetime(2024, 1, 2, 3, 4, 5))[:9] == (2024, 1, 2, 0, 0, 0, 1, 2, -1)
try:
    aware.timetuple(1)
    assert False, 'expected TypeError'
except TypeError as exc:
    assert str(exc) == 'datetime.timetuple() takes no arguments (1 given)'
try:
    datetime.date(2024, 1, 1).timetuple(1)
    assert False, 'expected TypeError'
except TypeError as exc:
    assert str(exc) == 'date.timetuple() takes no arguments (1 given)'

# === datetime.date() method ===

assert datetime.datetime(2024, 6, 15, 10, 30).date() == datetime.date(2024, 6, 15)

# === datetime.timestamp() ===

assert datetime.datetime(2024, 6, 15, 10, 30, 0, tzinfo=datetime.timezone.utc).timestamp() == 1718447400.0

# Aware timestamps use the exact difference from the UTC epoch, even across an offset.
_east = datetime.timezone(datetime.timedelta(hours=1))
assert datetime.datetime(1969, 12, 31, 23, 59, 59, 999999, tzinfo=datetime.timezone.utc).timestamp() == -0.000001
assert datetime.datetime(1970, 1, 1, 0, 59, 59, 999999, tzinfo=_east).timestamp() == -0.000001

# Beyond 2**53 microseconds, converting either operand to float before division can lose a microsecond.
_far = datetime.datetime(2300, 1, 1, microsecond=1, tzinfo=datetime.timezone.utc)
_elapsed = _far - datetime.datetime(1970, 1, 1, tzinfo=datetime.timezone.utc)
_second = datetime.timedelta(seconds=1)
assert _far.timestamp() == 10413792000.000002
assert _elapsed.total_seconds() == 10413792000.000002
assert _elapsed / _second == 10413792000.000002
assert _second / _elapsed == 1_000_000 / 10413792000000001

# === timedelta * int ===

assert datetime.timedelta(days=1) * 7 == datetime.timedelta(days=7)
assert 3 * datetime.timedelta(days=1) == datetime.timedelta(days=3)
assert datetime.timedelta(hours=2) * 0 == datetime.timedelta(0)

# === abs(timedelta) ===

assert abs(datetime.timedelta(days=-3)) == datetime.timedelta(days=3)
assert abs(datetime.timedelta(0)) == datetime.timedelta(0)
assert abs(datetime.timedelta(days=5)) == datetime.timedelta(days=5)

# === timedelta // int and timedelta / int ===

assert datetime.timedelta(days=1) // 2 == datetime.timedelta(hours=12)
assert datetime.timedelta(days=1) / 2 == datetime.timedelta(hours=12)
assert datetime.timedelta(microseconds=3) / 2 == datetime.timedelta(microseconds=2)
assert datetime.timedelta(days=1) * True == datetime.timedelta(days=1)
assert datetime.timedelta(days=1) * False == datetime.timedelta(0)
assert datetime.timedelta(days=1) / True == datetime.timedelta(days=1)
assert datetime.timedelta(days=1) // True == datetime.timedelta(days=1)
for compute in (
    lambda: datetime.timedelta(days=1) / 0,
    lambda: datetime.timedelta(days=1) // 0,
    lambda: datetime.timedelta(days=1) / False,
    lambda: datetime.timedelta(days=1) // False,
):
    try:
        compute()
        assert False, 'expected ZeroDivisionError'
    except ZeroDivisionError as e:
        assert str(e) == 'division by zero'

# === timedelta with ints past i64 ===
_us = datetime.timedelta(microseconds=1)
_int64_max_us = datetime.timedelta(days=106751991, seconds=14454, microseconds=775807)
assert _us * (2**63 - 1) == _int64_max_us
assert _us * 2**63 == _int64_max_us + _us
assert 2**63 * _us == _int64_max_us + _us
assert _us * -(2**63) == -_int64_max_us - _us
assert _us * -(2**63 + 1) == -_int64_max_us - 2 * _us
assert _us * 86399999999999999999 == datetime.timedelta.max
assert _us * -86399999913600000000 == datetime.timedelta.min
assert datetime.timedelta(0) * 2**64 == datetime.timedelta(0)
assert datetime.timedelta(0) * -(2**200) == datetime.timedelta(0)
# `/` rounds half to even, so only a divisor within twice the microsecond total is not zero
assert datetime.timedelta.max / 2**63 == datetime.timedelta(microseconds=9)
assert datetime.timedelta.max / -(2**63) == datetime.timedelta(microseconds=-9)
_even = _us * 2**64
assert _even / 2**65 == datetime.timedelta(0)
assert (_even + _us) / 2**65 == _us
assert (_even * 3) / 2**65 == datetime.timedelta(microseconds=2)
assert -_even / 2**65 == datetime.timedelta(0)
assert datetime.timedelta.min / 2**64 == datetime.timedelta(microseconds=-5)
# `//` floors, so opposite signs give -1 microsecond however large the divisor is
assert datetime.timedelta.max // 2**64 == datetime.timedelta(microseconds=4)
assert datetime.timedelta.min // 2**64 == datetime.timedelta(microseconds=-5)
# both ends of i128, one past each, and far outside it
for _big in (2**127 - 1, 2**127, 2**127 + 1, 2**200):
    for _pos, _neg in [(_us, -_us), (datetime.timedelta.max, datetime.timedelta.min)]:
        for _zero in (_pos / _big, _pos / -_big, _neg / _big, _neg / -_big, _pos // _big, _neg // -_big):
            assert _zero == datetime.timedelta(0)
        assert _pos // -_big == -_us
        assert _neg // _big == -_us
    assert datetime.timedelta(0) // -_big == datetime.timedelta(0)
for compute, exc_type, message in [
    (
        lambda: _us * 86400000000000000000,
        OverflowError,
        'days=1000000000; must have magnitude <= 999999999',
    ),
    (lambda: datetime.timedelta(days=1) * 2**64, OverflowError, 'Python int too large to convert to C int'),
    (lambda: _us * 2**127, OverflowError, 'Python int too large to convert to C int'),
    (lambda: _us * -(2**127), OverflowError, 'Python int too large to convert to C int'),
    (lambda: -(2**200) * _us, OverflowError, 'Python int too large to convert to C int'),
    (
        lambda: datetime.timedelta(days=1) * None,
        TypeError,
        "unsupported operand type(s) for *: 'datetime.timedelta' and 'NoneType'",
    ),
    (
        lambda: datetime.timedelta(days=1) / None,
        TypeError,
        "unsupported operand type(s) for /: 'datetime.timedelta' and 'NoneType'",
    ),
    (
        lambda: datetime.timedelta(days=1) % 2**64,
        TypeError,
        "unsupported operand type(s) for %: 'datetime.timedelta' and 'int'",
    ),
    (
        lambda: 2**64 / datetime.timedelta(days=1),
        TypeError,
        "unsupported operand type(s) for /: 'int' and 'datetime.timedelta'",
    ),
    (
        lambda: 2**64 // datetime.timedelta(days=1),
        TypeError,
        "unsupported operand type(s) for //: 'int' and 'datetime.timedelta'",
    ),
]:
    try:
        compute()
        assert False, 'expected an exception'
    except exc_type as e:
        assert str(e) == message

# === timedelta * float and timedelta / float ===
# The microsecond total is scaled by the float's exact ratio and rounded half to even.
assert datetime.timedelta(hours=1) * 1.5 == datetime.timedelta(minutes=90)
assert 1.5 * datetime.timedelta(hours=1) == datetime.timedelta(minutes=90)
assert datetime.timedelta(hours=1) / 1.5 == datetime.timedelta(minutes=40)
assert datetime.timedelta(seconds=1) / 3.0 == datetime.timedelta(microseconds=333333)
assert datetime.timedelta(days=1) * 1e-6 == datetime.timedelta(microseconds=86400)
assert datetime.timedelta(microseconds=3) * 0.5 == datetime.timedelta(microseconds=2)
assert datetime.timedelta(microseconds=5) * 0.5 == datetime.timedelta(microseconds=2)
assert datetime.timedelta(microseconds=-5) * 0.5 == datetime.timedelta(microseconds=-2)
assert datetime.timedelta(microseconds=-7) / 2.0 == datetime.timedelta(microseconds=-4)
assert datetime.timedelta(seconds=-1) * 0.3333333 == datetime.timedelta(microseconds=-333333)
assert datetime.timedelta(hours=1) * -2.0 == datetime.timedelta(hours=-2)
assert datetime.timedelta(days=1) * -0.0 == datetime.timedelta(0)
assert datetime.timedelta(seconds=1) * 1e-7 == datetime.timedelta(0)
assert datetime.timedelta(microseconds=1) * 5e-324 == datetime.timedelta(0)
assert datetime.timedelta.max * 1.0 == datetime.timedelta.max
assert datetime.timedelta.min / 1.0 == datetime.timedelta.min
for compute, exc_type, message in [
    (lambda: datetime.timedelta(hours=1) * float('inf'), OverflowError, 'cannot convert Infinity to integer ratio'),
    (lambda: datetime.timedelta(0) * float('-inf'), OverflowError, 'cannot convert Infinity to integer ratio'),
    (lambda: datetime.timedelta(hours=1) * float('nan'), ValueError, 'cannot convert NaN to integer ratio'),
    (lambda: datetime.timedelta(hours=1) / float('nan'), ValueError, 'cannot convert NaN to integer ratio'),
    (lambda: datetime.timedelta(hours=1) / 0.0, ZeroDivisionError, 'division by zero'),
    (lambda: datetime.timedelta(0) / -0.0, ZeroDivisionError, 'division by zero'),
    (lambda: datetime.timedelta.max / 0.5, OverflowError, 'days=1999999999; must have magnitude <= 999999999'),
    (
        lambda: datetime.timedelta.min * 1.0000000001,
        OverflowError,
        'days=-1000000000; must have magnitude <= 999999999',
    ),
    (lambda: datetime.timedelta(days=1) * 1e300, OverflowError, 'Python int too large to convert to C int'),
    (lambda: datetime.timedelta(days=1) / 5e-324, OverflowError, 'Python int too large to convert to C int'),
]:
    try:
        compute()
        assert False, 'expected an exception'
    except exc_type as e:
        assert str(e) == message
# Floor division and modulo by a float are not defined.
for compute, message in [
    (lambda: datetime.timedelta(days=1) // 2.0, "unsupported operand type(s) for //: 'datetime.timedelta' and 'float'"),
    (lambda: datetime.timedelta(days=1) % 2.0, "unsupported operand type(s) for %: 'datetime.timedelta' and 'float'"),
    (lambda: 2.0 / datetime.timedelta(days=1), "unsupported operand type(s) for /: 'float' and 'datetime.timedelta'"),
]:
    try:
        compute()
        assert False, 'expected TypeError'
    except TypeError as e:
        assert str(e) == message

# === date.fromisoformat ===

assert datetime.date.fromisoformat('2024-06-15') == datetime.date(2024, 6, 15)

try:
    datetime.date.fromisoformat('not-a-date')
    assert False, 'date.fromisoformat should reject invalid strings'
except ValueError as e:
    assert str(e) == "Invalid isoformat string: 'not-a-date'", f'date.fromisoformat error message: {e}'

# ISO week dates: `YYYY-Www-D`, and `YYYY-Www` for day 1
assert datetime.date.fromisoformat('2024-W01-1') == datetime.date(2024, 1, 1)
assert datetime.date.fromisoformat('2024-W01') == datetime.date(2024, 1, 1)
assert datetime.date.fromisoformat('2020-W53-7') == datetime.date(2021, 1, 3)
assert datetime.date.fromisoformat('0001-W01-1') == datetime.date(1, 1, 1)
assert datetime.date.fromisoformat('9999-W52-5') == datetime.date(9999, 12, 31)

for bad in [
    '2021-W53-1',
    '2024-W00-1',
    '2024-W01-0',
    '2024-W01-8',
    '2024-w01-1',
    '2024-W1-1',
    '0000-W01-1',
    '2024-W01-1x',
]:
    try:
        datetime.date.fromisoformat(bad)
        assert False, 'expected ValueError'
    except ValueError as e:
        assert str(e) == f"Invalid isoformat string: '{bad}'"

try:
    datetime.date.fromisoformat('9999-W52-6')
    assert False, 'expected ValueError'
except ValueError as e:
    assert str(e) == 'year must be in 1..9999, not 10000'

# === datetime.fromisoformat ===

assert datetime.datetime.fromisoformat('2024-06-15') == datetime.datetime(2024, 6, 15, 0, 0)
assert datetime.datetime.fromisoformat('2024-06-15T10:30:00') == datetime.datetime(2024, 6, 15, 10, 30)
assert datetime.datetime.fromisoformat('2024-06-15 10:30:00') == datetime.datetime(2024, 6, 15, 10, 30)
assert datetime.datetime.fromisoformat('2024-06-15T10:30') == datetime.datetime(2024, 6, 15, 10, 30)
assert datetime.datetime.fromisoformat('2024-06-15T10:30:00.123456') == datetime.datetime(
    2024, 6, 15, 10, 30, 0, 123456
)

iso_utc = datetime.datetime.fromisoformat('2024-06-15T10:30:00+00:00')
assert iso_utc == datetime.datetime(2024, 6, 15, 10, 30, tzinfo=datetime.timezone.utc)

# ISO week date as the date part
assert datetime.datetime.fromisoformat('2024-W01-1') == datetime.datetime(2024, 1, 1)
assert datetime.datetime.fromisoformat('2024-W01T10:00') == datetime.datetime(2024, 1, 1, 10, 0)
assert datetime.datetime.fromisoformat('2024-W01-1 10:00:05+01:00') == datetime.datetime(
    2024, 1, 1, 10, 0, 5, tzinfo=datetime.timezone(datetime.timedelta(hours=1))
)

for bad in ['2024-W01x', '2024-W01-1x', '0000-W01-1']:
    try:
        datetime.datetime.fromisoformat(bad)
        assert False, 'expected ValueError'
    except ValueError as e:
        assert str(e) == f"Invalid isoformat string: '{bad}'"

try:
    datetime.datetime.fromisoformat('9999-W52-6T00:00')
    assert False, 'expected ValueError'
except ValueError as e:
    assert str(e) == 'year must be in 1..9999, not 10000'

# === datetime.strptime ===

assert datetime.datetime.strptime('2024-06-15', '%Y-%m-%d') == datetime.datetime(2024, 6, 15, 0, 0)
assert datetime.datetime.strptime('2024-06-15 10:30:45', '%Y-%m-%d %H:%M:%S') == datetime.datetime(
    2024, 6, 15, 10, 30, 45
)
assert datetime.datetime.strptime('15/06/2024', '%d/%m/%Y') == datetime.datetime(2024, 6, 15, 0, 0)

try:
    datetime.datetime.strptime('2024-06-15', '%d/%m/%Y')
    assert False, 'strptime should reject mismatched format'
except ValueError as e:
    assert str(e) == "time data '2024-06-15' does not match format '%d/%m/%Y'", f'strptime error message: {e}'

# === keyword-only construction for date ===

assert datetime.date(year=2024, month=6, day=15) == datetime.date(2024, 6, 15)
assert datetime.date(2024, month=6, day=15) == datetime.date(2024, 6, 15)

try:
    datetime.date(2024, 1, 1, 1)
    assert False, 'date should reject too many positional args'
except TypeError as e:
    assert str(e) == 'date() takes at most 3 arguments (4 given)', f'date too many args message: {e}'

try:
    datetime.date(2024, 1, 1, foo=1)
    assert False, 'date should reject unknown keyword arg'
except TypeError as e:
    assert str(e) == 'date() takes at most 3 arguments (4 given)', f'date unknown kwarg message: {e}'

# === missing positional arguments for date ===

try:
    datetime.date()
    assert False, 'date() with no args should raise TypeError'
except TypeError as e:
    assert str(e) == "date() missing required argument 'year' (pos 1)", f'date() no args message: {e}'

try:
    datetime.date(2024)
    assert False, 'date() with 1 arg should raise TypeError'
except TypeError as e:
    assert str(e) == "date() missing required argument 'month' (pos 2)", f'date(year) message: {e}'

try:
    datetime.date(2024, 1)
    assert False, 'date() with 2 args should raise TypeError'
except TypeError as e:
    assert str(e) == "date() missing required argument 'day' (pos 3)", f'date(year, month) message: {e}'

# === keyword-only construction for datetime ===

assert datetime.datetime(year=2024, month=1, day=1, hour=12) == datetime.datetime(2024, 1, 1, 12)

try:
    datetime.datetime(2024, 1, 1, foo=1)
    assert False, 'datetime should reject unknown keyword arg'
except TypeError as e:
    assert str(e) == "datetime() got an unexpected keyword argument 'foo'", f'datetime unknown kwarg message: {e}'

# === missing positional arguments for datetime ===

try:
    datetime.datetime()
    assert False, 'datetime() with no args should raise TypeError'
except TypeError as e:
    assert str(e) == "datetime() missing required argument 'year' (pos 1)", f'datetime() no args message: {e}'

try:
    datetime.datetime(2024)
    assert False, 'datetime() with 1 arg should raise TypeError'
except TypeError as e:
    assert str(e) == "datetime() missing required argument 'month' (pos 2)", f'datetime(year) message: {e}'

try:
    datetime.datetime(2024, 1)
    assert False, 'datetime() with 2 args should raise TypeError'
except TypeError as e:
    assert str(e) == "datetime() missing required argument 'day' (pos 3)", f'datetime(year, month) message: {e}'

# === aware datetime arithmetic ===

utc = datetime.timezone.utc
aware_base = datetime.datetime(2024, 6, 15, 12, 0, 0, tzinfo=utc)
td_2h = datetime.timedelta(hours=2)

# aware datetime + timedelta
aware_add = aware_base + td_2h
assert aware_add == datetime.datetime(2024, 6, 15, 14, 0, 0, tzinfo=utc)
assert aware_add.tzinfo is utc

# aware datetime - timedelta
aware_sub = aware_base - td_2h
assert aware_sub == datetime.datetime(2024, 6, 15, 10, 0, 0, tzinfo=utc)
assert aware_sub.tzinfo is utc

# aware datetime - aware datetime
aware_diff = aware_base - datetime.datetime(2024, 6, 15, 10, 0, 0, tzinfo=utc)
assert aware_diff == datetime.timedelta(hours=2)

# aware datetime subtraction with different offsets
plus5 = datetime.timezone(datetime.timedelta(hours=5))
aware_plus5 = datetime.datetime(2024, 6, 15, 17, 0, 0, tzinfo=plus5)
diff_tz = aware_base - aware_plus5
assert diff_tz == datetime.timedelta(0)

# === aware datetime comparison ===

aware_a = datetime.datetime(2024, 1, 1, 12, 0, 0, tzinfo=utc)
aware_b = datetime.datetime(2024, 1, 1, 14, 0, 0, tzinfo=utc)
assert aware_a < aware_b
assert aware_b > aware_a
assert aware_a <= aware_a
assert aware_a >= aware_a
assert not (aware_a > aware_b), 'aware datetime not >'

# === naive datetime comparison ===

naive_a = datetime.datetime(2024, 1, 1, 10, 0, 0)
naive_b = datetime.datetime(2024, 1, 1, 12, 0, 0)
assert naive_a < naive_b
assert naive_b > naive_a
assert naive_a == naive_a
assert not (naive_a == naive_b), 'naive datetime inequality'

# === timedelta comparison ===

td_a = datetime.timedelta(days=1)
td_b = datetime.timedelta(days=2)
assert td_a < td_b
assert td_b > td_a
assert td_a <= td_a
assert td_a >= td_a
assert td_a == td_a
assert not (td_a == td_b), 'timedelta inequality'

# === timedelta repr with microseconds ===

assert repr(datetime.timedelta(microseconds=500)) == 'datetime.timedelta(microseconds=500)'
assert repr(datetime.timedelta(seconds=1, microseconds=500)) == ('datetime.timedelta(seconds=1, microseconds=500)')

# === datetime repr with seconds and microseconds ===

assert repr(datetime.datetime(2024, 1, 1, 0, 0, 30)) == 'datetime.datetime(2024, 1, 1, 0, 0, 30)'
assert repr(datetime.datetime(2024, 1, 1, 0, 0, 0, 123456)) == 'datetime.datetime(2024, 1, 1, 0, 0, 0, 123456)'
assert repr(datetime.datetime(2024, 1, 1, 0, 0, 30, 123456)) == ('datetime.datetime(2024, 1, 1, 0, 0, 30, 123456)')

# === datetime str with microseconds ===

assert str(datetime.datetime(2024, 1, 1, 10, 30, 0, 123456)) == '2024-01-01 10:30:00.123456'

# === datetime repr with UTC timezone ===

assert repr(datetime.datetime(2024, 1, 1, 0, 0, tzinfo=datetime.timezone.utc)) == (
    'datetime.datetime(2024, 1, 1, 0, 0, tzinfo=datetime.timezone.utc)'
)

# === datetime.replace with second/microsecond ===

dt_rep = datetime.datetime(2024, 6, 15, 10, 30, 45, 123456)
assert dt_rep.replace(second=0) == datetime.datetime(2024, 6, 15, 10, 30, 0, 123456)
assert dt_rep.replace(microsecond=0) == datetime.datetime(2024, 6, 15, 10, 30, 45, 0)
assert dt_rep.replace(year=2025, month=1, day=1, hour=0, minute=0, second=0, microsecond=0) == (
    datetime.datetime(2025, 1, 1, 0, 0)
)

# === date.replace ===

d_rep = datetime.date(2024, 6, 15)
assert d_rep.replace(year=2025) == datetime.date(2025, 6, 15)
assert d_rep.replace(month=1) == datetime.date(2024, 1, 15)
assert d_rep.replace(day=1) == datetime.date(2024, 6, 1)

# === date.isoformat ===

assert datetime.date(1, 1, 1).isoformat() == '0001-01-01'
assert datetime.date(9999, 12, 31).isoformat() == '9999-12-31'

# === datetime.isoformat with timezone ===

plus1 = datetime.timezone(datetime.timedelta(hours=1))
assert datetime.datetime(2024, 1, 15, 10, 30, tzinfo=plus1).isoformat() == '2024-01-15T10:30:00+01:00'

minus5 = datetime.timezone(datetime.timedelta(hours=-5))
assert datetime.datetime(2024, 1, 15, 10, 30, tzinfo=minus5).isoformat() == '2024-01-15T10:30:00-05:00'

# === datetime.isoformat with seconds and microseconds ===

assert datetime.datetime(2024, 1, 15, 10, 30, 45).isoformat() == '2024-01-15T10:30:45'

# === date arithmetic ===

assert datetime.date(2024, 3, 1) - datetime.date(2024, 2, 1) == datetime.timedelta(days=29)

# === date comparison ===

d_a = datetime.date(2024, 1, 1)
d_b = datetime.date(2024, 12, 31)
assert d_a < d_b
assert d_b > d_a
assert d_a <= d_a
assert d_a >= d_a

# === date attribute access ===

d_attr = datetime.date(2024, 6, 15)
assert d_attr.year == 2024
assert d_attr.month == 6
assert d_attr.day == 15

# === timedelta with milliseconds, minutes, hours, weeks ===

assert datetime.timedelta(milliseconds=1500) == datetime.timedelta(seconds=1, microseconds=500000)
assert datetime.timedelta(minutes=90) == datetime.timedelta(seconds=5400)
assert datetime.timedelta(hours=2) == datetime.timedelta(seconds=7200)
assert datetime.timedelta(weeks=1) == datetime.timedelta(days=7)

# === timedelta attributes ===

td_attrs = datetime.timedelta(days=3, seconds=7200, microseconds=500)
assert td_attrs.days == 3
assert td_attrs.seconds == 7200
assert td_attrs.microseconds == 500

# === timezone constructor edge cases ===

try:
    datetime.timezone(datetime.timedelta(hours=-24))
    assert False, 'timezone offset at -24 hours should raise ValueError'
except ValueError as e:
    assert str(e) == (
        'offset must be a timedelta strictly between -timedelta(hours=24) and timedelta(hours=24), '
        'not datetime.timedelta(days=-1)'
    ), f'timezone -24h range validation: {e}'

try:
    datetime.timezone()
    assert False, 'timezone() with no args should raise TypeError'
except TypeError as e:
    assert str(e) == "timezone() missing required argument 'offset' (pos 1)", f'timezone() no args message: {e}'

# === timezone repr and str ===

assert str(datetime.timezone.utc) == 'UTC'
assert str(datetime.timezone(datetime.timedelta(hours=5))) == 'UTC+05:00'
assert str(datetime.timezone(datetime.timedelta(hours=-5))) == 'UTC-05:00'
assert str(datetime.timezone(datetime.timedelta(hours=5, minutes=30))) == 'UTC+05:30'
assert str(datetime.timezone(datetime.timedelta(hours=0), 'MyTZ')) == 'MyTZ'

# === datetime.now with tz keyword arg ===

now_kw = datetime.datetime.now(tz=datetime.timezone.utc)
assert now_kw.tzinfo is not None

# === hash ===

assert hash(datetime.date(2024, 1, 1)) == hash(datetime.date(2024, 1, 1))
assert hash(datetime.datetime(2024, 1, 1, 12, 0)) == hash(datetime.datetime(2024, 1, 1, 12, 0))
assert hash(datetime.timedelta(days=1)) == hash(datetime.timedelta(days=1))

# === datetime.timestamp() for naive datetime ===

# naive datetimes use local time for timestamp, just check it returns a float
ts_naive = datetime.datetime(2024, 6, 15, 12, 0, 0).timestamp()
assert isinstance(ts_naive, float)

# === aware datetime timestamp ===

ts_aware = datetime.datetime(1970, 1, 1, 0, 0, 0, tzinfo=datetime.timezone.utc).timestamp()
assert ts_aware == 0.0, f'epoch aware timestamp should be 0.0, got {ts_aware}'

# === datetime constructor error: too many positional args (line 231) ===

try:
    datetime.datetime(2024, 1, 1, 0, 0, 0, 0, datetime.timezone.utc, 'extra')
    assert False, 'datetime with 9 positional args should raise TypeError'
except TypeError as e:
    assert str(e) == 'datetime() takes at most 8 positional arguments (9 given)', f'datetime too many args: {e}'

# === datetime constructor error: duplicate keyword args (lines 244-286) ===

try:
    datetime.datetime(2024, 1, 1, year=2024)
    assert False, 'positional+keyword year should raise TypeError'
except TypeError as e:
    assert str(e) == "argument for datetime() given by name ('year') and position (1)", f'dup year: {e}'

try:
    datetime.datetime(2024, 1, 1, day=1)
    assert False, 'positional+keyword day should raise TypeError'
except TypeError as e:
    assert str(e) == "argument for datetime() given by name ('day') and position (3)", f'dup day: {e}'

try:
    datetime.datetime(2024, 1, 1, 0, 30, minute=30)
    assert False, 'positional+keyword minute should raise TypeError'
except TypeError as e:
    assert str(e) == "argument for datetime() given by name ('minute') and position (5)", f'dup minute: {e}'

try:
    datetime.datetime(2024, 1, 1, 0, 0, 30, second=30)
    assert False, 'positional+keyword second should raise TypeError'
except TypeError as e:
    assert str(e) == "argument for datetime() given by name ('second') and position (6)", f'dup second: {e}'

try:
    datetime.datetime(2024, 1, 1, 0, 0, 0, 500, microsecond=500)
    assert False, 'positional+keyword microsecond should raise TypeError'
except TypeError as e:
    assert str(e) == "argument for datetime() given by name ('microsecond') and position (7)", f'dup microsecond: {e}'

try:
    datetime.datetime(2024, 1, 1, 0, 0, 0, 0, datetime.timezone.utc, tzinfo=datetime.timezone.utc)
    assert False, 'positional+keyword tzinfo should raise TypeError'
except TypeError as e:
    assert str(e) == "argument for datetime() given by name ('tzinfo') and position (8)", f'dup tzinfo: {e}'

# === datetime.now() error: too many positional args (lines 350-357) ===

try:
    datetime.datetime.now(datetime.timezone.utc, datetime.timezone.utc)
    assert False, 'datetime.now() with 2 args should raise TypeError'
except TypeError as e:
    assert str(e) == 'now() takes at most 1 argument (2 given)', f'datetime.now too many args: {e}'

# === datetime.now() error: arity checked before tz type ===

try:
    datetime.datetime.now(123, 456)
    assert False, 'datetime.now(123, 456) should raise TypeError'
except TypeError as e:
    assert str(e) == 'now() takes at most 1 argument (2 given)'

try:
    datetime.datetime.now(datetime.timezone.utc, badkw=1)
    assert False, 'datetime.now(utc, badkw=1) should raise TypeError'
except TypeError as e:
    assert str(e) == 'now() takes at most 1 argument (2 given)'

# === datetime.now() error: bad keyword argument (lines 370-374) ===

try:
    datetime.datetime.now(badkw=1)
    assert False, 'datetime.now(badkw=1) should raise TypeError'
except TypeError as e:
    assert str(e) == "now() got an unexpected keyword argument 'badkw'", f'datetime.now bad kwarg: {e}'

# === datetime.now() error: bad tz type (lines 380-382) ===

try:
    datetime.datetime.now(tz=123)
    assert False, 'datetime.now(tz=123) should raise TypeError'
except TypeError as e:
    assert str(e) == "tzinfo argument must be None or of a tzinfo subclass, not type 'int'", f'now bad tz: {e}'

# === datetime.now() error: duplicate tz (lines 376-378) ===

try:
    datetime.datetime.now(datetime.timezone.utc, tz=datetime.timezone.utc)
    assert False, 'datetime.now(utc, tz=utc) should raise TypeError for duplicate tz'
except TypeError as e:
    assert str(e) == 'now() takes at most 1 argument (2 given)', f'datetime.now dup tz message: {e}'

# === datetime.now() with tz=None ===

now_tz_none = datetime.datetime.now(tz=None)
assert now_tz_none.tzinfo is None

# === aware datetime arithmetic: add timedelta (lines 523-542) ===

utc = datetime.timezone.utc
aware_dt = datetime.datetime(2024, 6, 15, 12, 0, tzinfo=utc)
td = datetime.timedelta(hours=5)
result_add = aware_dt + td
assert repr(result_add) == 'datetime.datetime(2024, 6, 15, 17, 0, tzinfo=datetime.timezone.utc)', (
    f'aware datetime + timedelta: {result_add!r}'
)

# === aware datetime arithmetic: sub timedelta (lines 553-572) ===

result_sub = aware_dt - td
assert repr(result_sub) == 'datetime.datetime(2024, 6, 15, 7, 0, tzinfo=datetime.timezone.utc)', (
    f'aware datetime - timedelta: {result_sub!r}'
)

# === aware datetime - aware datetime (lines 583-602) ===

aware_a = datetime.datetime(2024, 6, 15, 12, 0, tzinfo=utc)
aware_b = datetime.datetime(2024, 6, 14, 10, 0, tzinfo=utc)
diff_aware = aware_a - aware_b
assert repr(diff_aware) == 'datetime.timedelta(days=1, seconds=7200)', f'aware sub: {diff_aware!r}'

# === naive datetime - naive datetime ===

naive_a = datetime.datetime(2024, 6, 15, 12, 0)
naive_b = datetime.datetime(2024, 6, 14, 10, 0)
diff_naive = naive_a - naive_b
assert repr(diff_naive) == 'datetime.timedelta(days=1, seconds=7200)', f'naive sub: {diff_naive!r}'

# === aware vs naive equality returns False (lines 911-921) ===

naive_dt = datetime.datetime(2024, 1, 1, 12, 0)
aware_dt2 = datetime.datetime(2024, 1, 1, 12, 0, tzinfo=utc)
assert not (naive_dt == aware_dt2), 'naive != aware should be False'
assert not (aware_dt2 == naive_dt), 'aware != naive should be False'

# === aware datetime comparison (lines 923-936) ===

aware_early = datetime.datetime(2024, 1, 1, 10, 0, tzinfo=utc)
aware_late = datetime.datetime(2024, 1, 1, 14, 0, tzinfo=utc)
assert aware_early < aware_late
assert aware_late > aware_early
assert aware_early <= aware_late
assert aware_late >= aware_early
assert aware_early <= aware_early
assert aware_early >= aware_early

# === aware datetime hash consistency (line 52) ===

hash_a = hash(datetime.datetime(2024, 1, 1, 12, 0, tzinfo=utc))
hash_b = hash(datetime.datetime(2024, 1, 1, 12, 0, tzinfo=utc))
assert hash_a == hash_b

# === datetime.isoweekday (lines 1027-1030) ===

monday_dt = datetime.datetime(2024, 1, 1, 12, 0)  # 2024-01-01 is a Monday
assert monday_dt.isoweekday() == 1, f'Monday isoweekday should be 1, got {monday_dt.isoweekday()}'

saturday_dt = datetime.datetime(2024, 1, 6, 12, 0)  # 2024-01-06 is a Saturday
assert saturday_dt.isoweekday() == 6, f'Saturday isoweekday should be 6, got {saturday_dt.isoweekday()}'

sunday_dt = datetime.datetime(2024, 1, 7, 12, 0)  # 2024-01-07 is a Sunday
assert sunday_dt.isoweekday() == 7, f'Sunday isoweekday should be 7, got {sunday_dt.isoweekday()}'

# === datetime.date() method (line 1038) ===

dt_with_time = datetime.datetime(2024, 6, 15, 12, 30, 45, 123456)
d = dt_with_time.date()
assert repr(d) == 'datetime.date(2024, 6, 15)', f'datetime.date() method: {d!r}'
assert isinstance(d, datetime.date)

# === datetime unknown attribute (line 1046) ===

try:
    datetime.datetime(2024, 1, 1).nosuchattr
    assert False, 'accessing unknown attribute should raise AttributeError'
except AttributeError as e:
    assert str(e) == "'datetime.datetime' object has no attribute 'nosuchattr'", f'datetime attr error: {e}'

# === datetime.replace with keyword args (lines 841-885) ===

dt_rep = datetime.datetime(2024, 6, 15, 12, 30, 45, 123456)
r_all = dt_rep.replace(year=2025, month=3, day=20, hour=8, minute=15, second=30, microsecond=999)
assert repr(r_all) == 'datetime.datetime(2025, 3, 20, 8, 15, 30, 999)', f'replace all fields: {r_all!r}'

# === datetime.replace error: unexpected keyword (lines 865-868) ===

try:
    dt_rep.replace(badkw=1)
    assert False, 'datetime.replace(badkw=1) should raise TypeError'
except TypeError as e:
    assert str(e) == "replace() got an unexpected keyword argument 'badkw'", f'datetime.replace bad kwarg: {e}'

# === datetime.strptime date-only format (line 431) ===

dt_strptime_date = datetime.datetime.strptime('2024-01-15', '%Y-%m-%d')
assert repr(dt_strptime_date) == 'datetime.datetime(2024, 1, 15, 0, 0)', f'strptime date-only: {dt_strptime_date!r}'

# === datetime.strptime with microseconds ===

dt_strptime_micro = datetime.datetime.strptime('2024-01-15 10:30:45.123456', '%Y-%m-%d %H:%M:%S.%f')
assert repr(dt_strptime_micro) == 'datetime.datetime(2024, 1, 15, 10, 30, 45, 123456)', (
    f'strptime with microseconds: {dt_strptime_micro!r}'
)

# === datetime.strptime error: bad format ===

try:
    datetime.datetime.strptime('not-a-date', '%Y-%m-%d')
    assert False, 'strptime with non-matching format should raise ValueError'
except ValueError as e:
    assert str(e) == "time data 'not-a-date' does not match format '%Y-%m-%d'", f'strptime bad format: {e}'

# === datetime bool is always True (lines 939-941) ===

assert bool(datetime.datetime(2024, 1, 1))
assert bool(datetime.datetime(1, 1, 1, 0, 0, 0, 0))

# === datetime isoformat (line 783, 1002-1007) ===

iso_plain = datetime.datetime(2024, 1, 1, 12, 30, 45, 123456).isoformat()
assert iso_plain == '2024-01-01T12:30:45.123456', f'isoformat plain: {iso_plain}'

iso_no_micro = datetime.datetime(2024, 1, 1, 12, 30, 45).isoformat()
assert iso_no_micro == '2024-01-01T12:30:45', f'isoformat no micro: {iso_no_micro}'

iso_aware = datetime.datetime(2024, 1, 1, 12, 0, tzinfo=utc).isoformat()
assert iso_aware == '2024-01-01T12:00:00+00:00', f'isoformat aware: {iso_aware}'

# === datetime strftime (lines 1009-1014) ===

dt_fmt = datetime.datetime(2024, 6, 15, 12, 30)
formatted = dt_fmt.strftime('%Y/%m/%d %H:%M')
assert formatted == '2024/06/15 12:30', f'strftime: {formatted}'

# === aware datetime replace preserves tzinfo (line 884) ===

aware_rep = datetime.datetime(2024, 6, 15, 12, 30, tzinfo=utc)
aware_rep_result = aware_rep.replace(year=2025)
assert aware_rep_result.tzinfo is not None
assert repr(aware_rep_result) == 'datetime.datetime(2025, 6, 15, 12, 30, tzinfo=datetime.timezone.utc)', (
    f'aware replace: {aware_rep_result!r}'
)

# === date bool is always True (date.rs py_bool) ===

assert bool(datetime.date(2024, 1, 1))
assert bool(datetime.date(1, 1, 1))

# === date ordering comparisons ===

assert datetime.date(2024, 1, 1) < datetime.date(2024, 1, 2)
assert datetime.date(2024, 1, 2) > datetime.date(2024, 1, 1)
assert datetime.date(2024, 1, 1) <= datetime.date(2024, 1, 1)
assert datetime.date(2024, 1, 1) >= datetime.date(2024, 1, 1)
assert datetime.date(2024, 1, 1) <= datetime.date(2024, 1, 2)
assert datetime.date(2024, 6, 15) >= datetime.date(2024, 6, 14)

# === date constructor: negative day (date.rs from_ymd) ===

try:
    datetime.date(2024, 1, -1)
    assert False, 'date(day=-1) should raise ValueError'
except ValueError as e:
    assert str(e) == 'day -1 must be in range 1..31 for month 1 in year 2024', f'date neg day: {e}'

# === date constructor: too many args (date.rs init) ===

try:
    datetime.date(2024, 1, 1, foo=1)
    assert False, 'date with extra kwarg should raise TypeError'
except TypeError as e:
    assert str(e) == 'date() takes at most 3 arguments (4 given)', f'date too many args: {e}'

# === date constructor: duplicate year kwarg (date.rs init) ===
# A kwarg naming an already-positional parameter is a *leftover* in CPython's
# parser: every missing-required error beats it, so the missing param
# surfaces first. (The conflict wording only appears when nothing else
# fails — see the datetime dup-kwarg tests below.)

try:
    datetime.date(2024, year=2024)
    assert False, 'date with duplicate year should raise TypeError'
except TypeError as e:
    assert str(e) == "date() missing required argument 'month' (pos 2)", f'date dup year: {e}'

# === date constructor: duplicate month kwarg (date.rs init) ===

try:
    datetime.date(2024, 1, month=1)
    assert False, 'date with duplicate month should raise TypeError'
except TypeError as e:
    assert str(e) == "date() missing required argument 'day' (pos 3)", f'date dup month: {e}'

# === date.replace() unexpected keyword (date.rs extract_date_replace_kwargs) ===

try:
    datetime.date(2024, 1, 1).replace(foo=1)
    assert False, 'date.replace(foo=1) should raise TypeError'
except TypeError as e:
    assert str(e) == "replace() got an unexpected keyword argument 'foo'", f'date.replace bad kwarg: {e}'

# === timedelta overflow (timedelta.rs new) ===

try:
    datetime.timedelta(days=1000000000)
    assert False, 'timedelta with 1e9 days should raise OverflowError'
except OverflowError as e:
    assert str(e) == 'days=1000000000; must have magnitude <= 999999999', f'td overflow: {e}'

try:
    datetime.timedelta(days=-1000000000)
    assert False, 'timedelta with -1e9 days should raise OverflowError'
except OverflowError as e:
    assert str(e) == 'days=-1000000000; must have magnitude <= 999999999', f'td neg overflow: {e}'

# === timedelta constructor: duplicate kwargs (timedelta.rs init) ===
# Both engines use the clinic conflict wording "argument for X given by
# name (...) and position (...)"; only the descriptor differs — CPython
# reports the underlying `__new__()`, Monty the visible `timedelta()`.

try:
    datetime.timedelta(1, days=1)
    assert False, 'timedelta with duplicate days should raise TypeError'
except TypeError as e:
    if _monty:
        assert str(e) == "argument for timedelta() given by name ('days') and position (1)", f'td dup days: {e}'
    else:
        assert str(e) == "argument for timedelta() given by name ('days') and position (1)", f'td dup days: {e}'

try:
    datetime.timedelta(1, 2, seconds=2)
    assert False, 'timedelta with duplicate seconds should raise TypeError'
except TypeError as e:
    if _monty:
        assert str(e) == "argument for timedelta() given by name ('seconds') and position (2)", f'td dup seconds: {e}'
    else:
        assert str(e) == "argument for timedelta() given by name ('seconds') and position (2)", f'td dup seconds: {e}'

try:
    datetime.timedelta(1, 2, 3, microseconds=3)
    assert False, 'timedelta with duplicate microseconds should raise TypeError'
except TypeError as e:
    if _monty:
        assert str(e) == "argument for timedelta() given by name ('microseconds') and position (3)", (
            f'td dup micro: {e}'
        )
    else:
        assert str(e) == "argument for timedelta() given by name ('microseconds') and position (3)", (
            f'td dup micro: {e}'
        )

# === timedelta constructor: unexpected keyword (timedelta.rs init) ===

try:
    datetime.timedelta(foo=1)
    assert False, 'timedelta with unexpected kwarg should raise TypeError'
except TypeError as e:
    if _monty:
        assert str(e) == "timedelta() got an unexpected keyword argument 'foo'", f'td foo kw: {e}'
    else:
        assert str(e) == "timedelta() got an unexpected keyword argument 'foo'", f'td foo kw: {e}'

# === FromArgs migration: invalid argument-type coverage ===
# Monty's int extraction reports CPython's `'<type>' object cannot be
# interpreted as an integer`. timedelta is the one remaining divergence:
# CPython's timedelta constructor names the component (`unsupported type for
# timedelta days component: str`), which would need argument-name-aware
# wording in the extraction machinery — see limitations/datetime.md.

# timedelta: positional days as wrong type
try:
    datetime.timedelta('x')
    assert False, 'timedelta(non-int) should raise TypeError'
except TypeError as e:
    if _monty:
        assert str(e) == "'str' object cannot be interpreted as an integer", f'td non-int days: {e}'
    else:
        assert str(e) == 'unsupported type for timedelta days component: str', f'td non-int days: {e}'

# timedelta: all seven arguments accepted positionally
assert datetime.timedelta(1, 2, 3, 4, 5, 6, 7) == datetime.timedelta(
    days=1, seconds=2, microseconds=3, milliseconds=4, minutes=5, hours=6, weeks=7
)
assert datetime.timedelta(0, 0, 0, 500) == datetime.timedelta(milliseconds=500)
assert datetime.timedelta(0, 0, 0, 0, 2) == datetime.timedelta(minutes=2)
assert datetime.timedelta(0, 0, 0, 0, 0, 3) == datetime.timedelta(hours=3)
assert datetime.timedelta(0, 0, 0, 0, 0, 0, 1) == datetime.timedelta(weeks=1)
assert datetime.timedelta(1, 2, 3, 4, hours=6) == datetime.timedelta(
    days=1, seconds=2, microseconds=3, milliseconds=4, hours=6
)

try:
    datetime.timedelta(1, 2, 3, 4, 5, 6, 7, 8)
    assert False, 'timedelta with 8 positional args should raise TypeError'
except TypeError as e:
    assert str(e) == 'timedelta() takes at most 7 arguments (8 given)'

try:
    datetime.timedelta(1, 2, 3, 4, 5, 6, 7, badkw=1)
    assert False, 'timedelta with 8 total args should raise TypeError'
except TypeError as e:
    assert str(e) == 'timedelta() takes at most 7 arguments (8 given)'

try:
    datetime.timedelta(1, days=2)
    assert False, 'timedelta with duplicate days should raise TypeError'
except TypeError as e:
    assert str(e) == "argument for timedelta() given by name ('days') and position (1)"

# timedelta: milliseconds as wrong type via keyword argument
try:
    datetime.timedelta(milliseconds=[1, 2])
    assert False, 'timedelta(milliseconds=non-int) should raise TypeError'
except TypeError as e:
    if _monty:
        assert str(e) == "'list' object cannot be interpreted as an integer", f'td non-int ms kw: {e}'
    else:
        assert str(e) == 'unsupported type for timedelta milliseconds component: list', f'td non-int ms kw: {e}'

# datetime.replace: kw_only year as wrong type
base_dt = datetime.datetime(2024, 6, 15)
try:
    base_dt.replace(year='nope')
    assert False, 'datetime.replace(year=str) should raise TypeError'
except TypeError as e:
    assert str(e) == "'str' object cannot be interpreted as an integer", f'dt.replace bad type: {e}'

# datetime.replace: positional and mixed positional/keyword arguments
pos_dt = datetime.datetime(2024, 6, 15, 10, 30, 45, 123456)
assert pos_dt.replace(2025) == datetime.datetime(2025, 6, 15, 10, 30, 45, 123456)
assert pos_dt.replace(2025, 3, 20) == datetime.datetime(2025, 3, 20, 10, 30, 45, 123456)
assert pos_dt.replace(2025, 3, hour=8) == datetime.datetime(2025, 3, 15, 8, 30, 45, 123456)
assert pos_dt.replace(2025, 2, 3, 4, 5, 6, 7, datetime.timezone.utc) == datetime.datetime(
    2025, 2, 3, 4, 5, 6, 7, tzinfo=datetime.timezone.utc
)
assert pos_dt.replace(tzinfo=datetime.timezone.utc).replace(2025, 2, 3, 4, 5, 6, 7, None) == datetime.datetime(
    2025, 2, 3, 4, 5, 6, 7
)
assert pos_dt.replace(2025, fold=1) == datetime.datetime(2025, 6, 15, 10, 30, 45, 123456)

try:
    pos_dt.replace(fold=2)
    assert False, 'datetime.replace(fold=2) should raise ValueError'
except ValueError as e:
    assert str(e) == 'fold must be either 0 or 1, not 2'

try:
    pos_dt.replace(2025, 2, 3, 4, 5, 6, 7, None, 1)
    assert False, 'datetime.replace with 9 positional args should raise TypeError'
except TypeError as e:
    assert str(e) == 'replace() takes at most 8 positional arguments (9 given)'

try:
    pos_dt.replace(2025, 2, 3, 4, 5, 6, 7, None, fold=0, badkw=1)
    assert False, 'datetime.replace with 10 total args should raise TypeError'
except TypeError as e:
    assert str(e) == 'replace() takes at most 9 arguments (10 given)'

try:
    pos_dt.replace(2025, year=2026)
    assert False, 'datetime.replace with duplicate year should raise TypeError'
except TypeError as e:
    assert str(e) == "argument for replace() given by name ('year') and position (1)"

# time.replace: positional and mixed positional/keyword arguments
pos_t = datetime.time(1, 2, 3, 4)
assert pos_t.replace(5) == datetime.time(5, 2, 3, 4)
assert pos_t.replace(5, 6, fold=1) == datetime.time(5, 6, 3, 4, fold=1)
assert pos_t.replace(5, 6, fold=1).fold == 1
assert pos_t.replace(5, 6, 7, 8, datetime.timezone.utc) == datetime.time(5, 6, 7, 8, tzinfo=datetime.timezone.utc)
assert pos_t.replace(tzinfo=datetime.timezone.utc).replace(5, 6, 7, 8, None) == datetime.time(5, 6, 7, 8)

try:
    pos_t.replace(5, 6, 7, 8, None, 1)
    assert False, 'time.replace with 6 positional args should raise TypeError'
except TypeError as e:
    assert str(e) == 'replace() takes at most 5 positional arguments (6 given)'

try:
    pos_t.replace(5, 6, 7, 8, None, fold=0, badkw=1)
    assert False, 'time.replace with 7 total args should raise TypeError'
except TypeError as e:
    assert str(e) == 'replace() takes at most 6 arguments (7 given)'

try:
    pos_t.replace(5, hour=6)
    assert False, 'time.replace with duplicate hour should raise TypeError'
except TypeError as e:
    assert str(e) == "argument for replace() given by name ('hour') and position (1)"

# date.replace: day as wrong type
base_date = datetime.date(2024, 6, 15)
try:
    base_date.replace(day='last')
    assert False, 'date.replace(day=str) should raise TypeError'
except TypeError as e:
    assert str(e) == "'str' object cannot be interpreted as an integer", f'date.replace bad type: {e}'

# date.replace and datetime.replace read each field as a C int, like their constructors
for replace, kwargs in [
    (base_date.replace, {'year': 2**31}),
    (base_date.replace, {'month': -(2**31) - 1}),
    (base_date.replace, {'day': 2**100}),
    (base_dt.replace, {'hour': 2**31}),
    (base_dt.replace, {'microsecond': -(2**63)}),
    (base_dt.replace, {'year': 2**100}),
]:
    try:
        replace(**kwargs)
        assert False, 'expected OverflowError'
    except OverflowError as e:
        assert str(e) == 'Python int too large to convert to C int'

# datetime constructor: missing required positional (yields a precise message,
# shared with CPython's `PyArg_ParseTupleAndKeywords`)
try:
    datetime.datetime(year=2024, month=6)
    assert False, 'datetime missing day should raise TypeError'
except TypeError as e:
    assert str(e) == "datetime() missing required argument 'day' (pos 3)", f'dt missing day: {e}'

# datetime constructor: wrong type for required positional
try:
    datetime.datetime('twenty-four', 6, 15)
    assert False, 'datetime non-int year should raise TypeError'
except TypeError as e:
    assert str(e) == "'str' object cannot be interpreted as an integer", f'dt non-int year: {e}'

# datetime constructor: wrong type for optional positional (microsecond)
try:
    datetime.datetime(2024, 6, 15, 0, 0, 0, 'oops')
    assert False, 'datetime non-int microsecond should raise TypeError'
except TypeError as e:
    assert str(e) == "'str' object cannot be interpreted as an integer", f'dt non-int microsec: {e}'

# datetime constructor: wrong type for kw-only-style microsecond (via kwarg path)
try:
    datetime.datetime(2024, 6, 15, microsecond='nope')
    assert False, 'datetime non-int microsecond kwarg should raise TypeError'
except TypeError as e:
    assert str(e) == "'str' object cannot be interpreted as an integer", f'dt non-int microsec kw: {e}'

# === timedelta str with microseconds (timedelta.rs py_str) ===

assert str(datetime.timedelta(seconds=1, microseconds=500)) == '0:00:01.000500'
assert str(datetime.timedelta(microseconds=1)) == '0:00:00.000001'
assert str(datetime.timedelta(days=1, microseconds=123456)) == '1 day, 0:00:00.123456'

# === timedelta ordering comparisons ===

assert datetime.timedelta(days=1) < datetime.timedelta(days=2)
assert datetime.timedelta(days=2) > datetime.timedelta(days=1)
assert datetime.timedelta(days=1) <= datetime.timedelta(days=1)
assert datetime.timedelta(days=1) >= datetime.timedelta(days=1)
assert datetime.timedelta(seconds=30) < datetime.timedelta(seconds=60)
assert datetime.timedelta(days=1) >= datetime.timedelta(seconds=86399)

# === timezone constructor: too many args (timezone.rs init) ===

try:
    datetime.timezone(datetime.timedelta(0), 'UTC', 'extra')
    assert False, 'timezone with 3 args should raise TypeError'
except TypeError as e:
    assert str(e) == 'timezone() takes at most 2 arguments (3 given)', f'tz too many: {e}'

# === timezone constructor: unexpected keyword (timezone.rs init) ===

try:
    datetime.timezone(datetime.timedelta(0), foo='bar')
    assert False, 'timezone with unexpected kwarg should raise TypeError'
except TypeError as e:
    assert str(e) == "timezone() got an unexpected keyword argument 'foo'", f'tz bad kwarg: {e}'

# === timezone constructor: non-timedelta offset (timezone.rs extract_offset_seconds) ===

try:
    datetime.timezone(3600)
    assert False, 'timezone(int) should raise TypeError'
except TypeError as e:
    assert str(e) == "timezone() argument 'offset' must be datetime.timedelta, not int", f'tz non-td offset: {e}'

# None offset reports `None`, not `NoneType` (CPython _PyArg_BadArgument special case)
try:
    datetime.timezone(None)
    assert False, 'timezone(None) should raise TypeError'
except TypeError as e:
    assert str(e) == "timezone() argument 'offset' must be datetime.timedelta, not None", f'tz None offset: {e}'

# === timezone constructor: non-string name (timezone.rs extract_name) ===

try:
    datetime.timezone(datetime.timedelta(0), 123)
    assert False, 'timezone(td, int) should raise TypeError'
except TypeError as e:
    assert str(e) == "timezone() argument 'name' must be str, not int", f'tz non-str name: {e}'

# === timezone constructor: offset out of range (timezone.rs extract_offset_seconds) ===

try:
    datetime.timezone(datetime.timedelta(hours=25))
    assert False, 'timezone with 25h offset should raise ValueError'
except ValueError as e:
    assert 'strictly between' in str(e), f'tz out of range: {e}'

try:
    datetime.timezone(datetime.timedelta(hours=-25))
    assert False, 'timezone with -25h offset should raise ValueError'
except ValueError as e:
    assert 'strictly between' in str(e), f'tz neg out of range: {e}'

# === timezone equality (timezone.rs PartialEq) ===

tz_five = datetime.timezone(datetime.timedelta(hours=5))
tz_five_b = datetime.timezone(datetime.timedelta(hours=5))
tz_six = datetime.timezone(datetime.timedelta(hours=6))
assert tz_five == tz_five_b
assert tz_five != tz_six
assert not (tz_five != tz_five_b), 'same offset timezones should not be not-equal'

# === datetime constructor: duplicate month (datetime.rs init) ===

try:
    datetime.datetime(2024, 1, 1, month=1)
    assert False, 'datetime with duplicate month should raise TypeError'
except TypeError as e:
    assert str(e) == "argument for datetime() given by name ('month') and position (2)", f'dt dup month: {e}'


# === reprs and error messages carry the `datetime.` prefix, `__name__` does not ===

assert repr(datetime.date) == "<class 'datetime.date'>"
assert repr(datetime.datetime) == "<class 'datetime.datetime'>"
assert repr(datetime.time) == "<class 'datetime.time'>"
assert repr(datetime.timedelta) == "<class 'datetime.timedelta'>"
assert repr(datetime.timezone) == "<class 'datetime.timezone'>"

assert datetime.date.__name__ == 'date'
assert datetime.datetime.__name__ == 'datetime'
assert datetime.time.__name__ == 'time'
assert datetime.timedelta.__name__ == 'timedelta'
assert datetime.timezone.__name__ == 'timezone'

_values = [
    (datetime.date(2024, 1, 1), 'datetime.date'),
    (datetime.datetime(2024, 1, 1), 'datetime.datetime'),
    (datetime.time(1, 2), 'datetime.time'),
    (datetime.timedelta(days=1), 'datetime.timedelta'),
    (datetime.timezone.utc, 'datetime.timezone'),
]
for _value, _name in _values:
    try:
        _value + 1
        assert False, 'expected TypeError'
    except TypeError as e:
        assert str(e) == f"unsupported operand type(s) for +: '{_name}' and 'int'", f'operand type name: {e}'


# === GC must follow datetime.tzinfo_ref ===
# Regression: aware datetimes retain the tzinfo as a private heap reference,
# so the GC mark phase must follow it. Without that, a cycle-triggered
# collection sweeps the tzinfo while the datetime still points at the freed
# slot, causing the next `dt.tzinfo` access to either panic with
# `HeapEntries::get - data already freed` or read whatever was reallocated
# into the slot.
tz_keepalive = datetime.timezone(datetime.timedelta(hours=5))
dt_keepalive = datetime.datetime(2024, 1, 1, tzinfo=tz_keepalive)
tz_keepalive = None  # only `dt_keepalive` keeps the timezone alive now

# Flip `may_have_cycles=true` and trigger one allocation; under
# `--features memory-model-checks` (CI default) GC fires on every alloc.
gc_seed = []
gc_seed.append(gc_seed)
_ = []  # triggers GC

assert str(dt_keepalive.tzinfo) == 'UTC+05:00'


# === timedelta divided by timedelta ===
_a, _b = datetime.timedelta(hours=3), datetime.timedelta(hours=2)
assert _a / _b == 1.5
assert _a // _b == 1
assert _a % _b == datetime.timedelta(hours=1)
assert divmod(_a, _b) == (1, datetime.timedelta(hours=1))
assert datetime.timedelta(seconds=1) / datetime.timedelta(microseconds=1) == 1000000.0
assert datetime.timedelta(hours=2) / datetime.timedelta(hours=2) == 1.0
assert datetime.timedelta(0) / _b == 0.0
assert datetime.timedelta(0) // _b == 0
# floor semantics carry through to negatives, as they do for ints
assert datetime.timedelta(hours=-3) // _b == -2
assert datetime.timedelta(hours=-3) % _b == datetime.timedelta(hours=1)
assert divmod(datetime.timedelta(hours=-3), _b) == (-2, datetime.timedelta(hours=1))
# a negative divisor floors too, and the remainder takes its sign
_neg = datetime.timedelta(hours=-2)
assert _a // _neg == -2
assert _a % _neg == datetime.timedelta(hours=-1)
assert divmod(_a, _neg) == (-2, datetime.timedelta(hours=-1))
assert datetime.timedelta(hours=-3) // _neg == 1
assert datetime.timedelta(hours=-3) % _neg == datetime.timedelta(hours=-1)
assert datetime.timedelta(hours=1) // datetime.timedelta(hours=-1) == -1
assert datetime.timedelta(hours=1) % datetime.timedelta(hours=-1) == datetime.timedelta(0)
# counting every microsecond in the range overflows i64, so the quotient is a big int
assert datetime.timedelta.max // datetime.timedelta.resolution == 86399999999999999999
assert datetime.timedelta.min // datetime.timedelta.resolution == -86399999913600000000
assert datetime.timedelta.max % datetime.timedelta.resolution == datetime.timedelta(0)
# dividing by an int still yields a timedelta, floored the same way
assert _a / 2 == datetime.timedelta(hours=1, minutes=30)
assert _a // 2 == datetime.timedelta(hours=1, minutes=30)
assert datetime.timedelta(microseconds=3) // -2 == datetime.timedelta(microseconds=-2)
assert datetime.timedelta(microseconds=-3) // 2 == datetime.timedelta(microseconds=-2)
assert datetime.timedelta(microseconds=-3) // -2 == datetime.timedelta(microseconds=1)

_zero = datetime.timedelta(0)
try:
    _a / _zero
    assert False, 'expected ZeroDivisionError'
except ZeroDivisionError as e:
    assert str(e) == 'division by zero'

try:
    _a // _zero
    assert False, 'expected ZeroDivisionError'
except ZeroDivisionError as e:
    assert str(e) == 'division by zero'

try:
    _a % _zero
    assert False, 'expected ZeroDivisionError'
except ZeroDivisionError as e:
    assert str(e) == 'division by zero'

try:
    divmod(_a, _zero)
    assert False, 'expected ZeroDivisionError'
except ZeroDivisionError as e:
    assert str(e) == 'division by zero'

# === utcoffset / tzname / dst on datetime ===
# Only fixed offsets exist, so `dst()` is always None, and a naive datetime
# answers None to all three.
_tz_p1 = datetime.timezone(datetime.timedelta(hours=1), 'P1')
_dt_naive = datetime.datetime(2024, 6, 15, 12, 30)
_dt_aware = datetime.datetime(2024, 6, 15, 12, 30, tzinfo=_tz_p1)

assert _dt_naive.utcoffset() is None
assert _dt_naive.tzname() is None
assert _dt_naive.dst() is None
assert _dt_aware.utcoffset() == datetime.timedelta(hours=1)
assert _dt_aware.tzname() == 'P1'
assert _dt_aware.dst() is None
assert datetime.datetime(2024, 6, 15, tzinfo=utc).utcoffset() == datetime.timedelta(0)
assert datetime.datetime(2024, 6, 15, tzinfo=utc).tzname() == 'UTC'
assert datetime.datetime(2024, 6, 15, tzinfo=datetime.timezone(datetime.timedelta(minutes=-90))).tzname() == 'UTC-01:30'

try:
    _dt_aware.utcoffset(1)
    assert False, 'expected TypeError'
except TypeError as e:
    assert str(e) == 'datetime.utcoffset() takes no arguments (1 given)'

try:
    _dt_aware.tzname(1)
    assert False, 'expected TypeError'
except TypeError as e:
    assert str(e) == 'datetime.tzname() takes no arguments (1 given)'

try:
    _dt_aware.dst(1)
    assert False, 'expected TypeError'
except TypeError as e:
    assert str(e) == 'datetime.dst() takes no arguments (1 given)'

# === utcoffset / tzname / dst on timezone ===
# The `dt` argument is ignored (a fixed offset is the same at every instant)
# but must still be a datetime or None.
assert _tz_p1.utcoffset(None) == datetime.timedelta(hours=1)
assert _tz_p1.utcoffset(_dt_naive) == datetime.timedelta(hours=1)
assert _tz_p1.tzname(None) == 'P1'
assert _tz_p1.dst(None) is None
assert utc.utcoffset(None) == datetime.timedelta(0)
assert utc.tzname(None) == 'UTC'
assert datetime.timezone(datetime.timedelta(minutes=-90)).tzname(None) == 'UTC-01:30'

try:
    _tz_p1.utcoffset()
    assert False, 'expected TypeError'
except TypeError as e:
    assert str(e) == 'timezone.utcoffset() takes exactly one argument (0 given)'

try:
    _tz_p1.tzname()
    assert False, 'expected TypeError'
except TypeError as e:
    assert str(e) == 'timezone.tzname() takes exactly one argument (0 given)'

try:
    _tz_p1.dst()
    assert False, 'expected TypeError'
except TypeError as e:
    assert str(e) == 'timezone.dst() takes exactly one argument (0 given)'

try:
    _tz_p1.utcoffset(5)
    assert False, 'expected TypeError'
except TypeError as e:
    assert str(e) == 'utcoffset(dt) argument must be a datetime instance or None, not int'

try:
    _tz_p1.tzname(5)
    assert False, 'expected TypeError'
except TypeError as e:
    assert str(e) == 'tzname(dt) argument must be a datetime instance or None, not int'

try:
    _tz_p1.dst(5)
    assert False, 'expected TypeError'
except TypeError as e:
    assert str(e) == 'dst(dt) argument must be a datetime instance or None, not int'

# === datetime.combine ===
_d = datetime.date(2024, 6, 15)
_t = datetime.time(10, 30, 45, 123456)
assert datetime.datetime.combine(_d, _t) == datetime.datetime(2024, 6, 15, 10, 30, 45, 123456)
assert datetime.datetime.combine(_d, _t).tzinfo is None
assert datetime.datetime.combine(date=_d, time=_t) == datetime.datetime(2024, 6, 15, 10, 30, 45, 123456)
# the time's tzinfo carries over, object identity included
assert datetime.datetime.combine(_d, datetime.time(1, 2, tzinfo=_tz_p1)).tzinfo is _tz_p1
# ...unless a third argument overrides it, `None` included
assert datetime.datetime.combine(_d, datetime.time(1, 2, tzinfo=_tz_p1), utc).tzinfo is utc
assert datetime.datetime.combine(_d, datetime.time(1, 2, tzinfo=_tz_p1), None).tzinfo is None
assert datetime.datetime.combine(_d, _t, tzinfo=utc).tzinfo is utc
# a datetime is accepted as the date argument; only its date part is used
assert datetime.datetime.combine(datetime.datetime(2020, 5, 6, 7, 8), datetime.time(1, 2)) == datetime.datetime(
    2020, 5, 6, 1, 2
)

for _args, _msg in [
    ((_d,), "combine() missing required argument 'time' (pos 2)"),
    ((_d, _t, utc, 1), 'combine() takes at most 3 arguments (4 given)'),
    (('x', _t), "combine() argument 'date' must be datetime.date, not str"),
    ((_d, 'x'), "combine() argument 'time' must be datetime.time, not str"),
    # (a `date` as argument 2 is excluded: Monty names it `date` where CPython
    # says `datetime.date` — see limitations/datetime.md)
    ((_d, _t, 5), "tzinfo argument must be None or of a tzinfo subclass, not type 'int'"),
]:
    try:
        datetime.datetime.combine(*_args)
        assert False, 'expected TypeError'
    except TypeError as e:
        assert str(e) == _msg

# === class constants ===
assert datetime.date.min == datetime.date(1, 1, 1)
assert datetime.date.max == datetime.date(9999, 12, 31)
assert datetime.date.resolution == datetime.timedelta(days=1)
assert datetime.datetime.min == datetime.datetime(1, 1, 1, 0, 0)
assert datetime.datetime.max == datetime.datetime(9999, 12, 31, 23, 59, 59, 999999)
assert datetime.datetime.resolution == datetime.timedelta(microseconds=1)
assert datetime.timedelta.min == datetime.timedelta(days=-999999999)
assert datetime.timedelta.max == datetime.timedelta(days=999999999, seconds=86399, microseconds=999999)
assert datetime.timedelta.resolution == datetime.timedelta(microseconds=1)
assert datetime.timezone.min == datetime.timezone(datetime.timedelta(hours=-23, minutes=-59))
assert datetime.timezone.max == datetime.timezone(datetime.timedelta(hours=23, minutes=59))
assert datetime.timezone.utc == datetime.timezone(datetime.timedelta(0))

assert datetime.date.min < datetime.date.max
assert datetime.datetime.min < datetime.datetime.max
assert datetime.timedelta.min < datetime.timedelta.max
assert repr(datetime.date.max) == 'datetime.date(9999, 12, 31)'
assert repr(datetime.datetime.max) == 'datetime.datetime(9999, 12, 31, 23, 59, 59, 999999)'
assert repr(datetime.timedelta.min) == 'datetime.timedelta(days=-999999999)'
assert str(datetime.timezone.min) == 'UTC-23:59'

# `timezone.utc` is a singleton on both interpreters; the other class constants
# are allocated per access here but cached in CPython (see limitations).
assert datetime.timezone.utc is datetime.timezone.utc

# === Arithmetic across the full civil range ===

assert datetime.date.min + (datetime.date.max - datetime.date.min) == datetime.date.max
assert datetime.date.max - (datetime.date.max - datetime.date.min) == datetime.date.min
assert datetime.date.max + datetime.timedelta(0) == datetime.date.max
assert datetime.datetime.min + (datetime.datetime.max - datetime.datetime.min) == datetime.datetime.max
assert datetime.datetime.max - (datetime.datetime.max - datetime.datetime.min) == datetime.datetime.min

# === Aware arithmetic at the civil boundaries ===

for _offset in [-86399, 86399]:
    _tz = datetime.timezone(datetime.timedelta(seconds=_offset))
    for _boundary, _seconds in [(datetime.datetime.min, -62135596800), (datetime.datetime.max, 253402300799)]:
        _aware_boundary = _boundary.replace(tzinfo=_tz)
        assert _aware_boundary + datetime.timedelta(0) == _aware_boundary
        assert _aware_boundary - _aware_boundary == datetime.timedelta(0)
        assert _aware_boundary.replace(microsecond=0).timestamp() == _seconds - _offset
        assert {_aware_boundary: 42}[_aware_boundary.replace()] == 42
    _first = datetime.datetime.min.replace(tzinfo=_tz)
    _last = datetime.datetime.max.replace(tzinfo=_tz)
    assert _last - _first == datetime.timedelta(days=3652058, seconds=86399, microseconds=999999)
    assert _last - datetime.timedelta(microseconds=1) == _last.replace(microsecond=999998)

# === fromtimestamp ===
# Only aware results here: a naive result is the host's wall time, so those checks live
# in datetime__zone_default.py, which Windows CPython skips.
assert repr(datetime.datetime.fromtimestamp(1700000000, datetime.timezone.utc)) == (
    'datetime.datetime(2023, 11, 14, 22, 13, 20, tzinfo=datetime.timezone.utc)'
)
assert datetime.datetime.fromtimestamp(1700000000.123456789, datetime.timezone.utc) == datetime.datetime(
    2023, 11, 14, 22, 13, 20, 123457, tzinfo=datetime.timezone.utc
)
assert datetime.datetime.fromtimestamp(True, datetime.timezone.utc) == datetime.datetime(
    1970, 1, 1, 0, 0, 1, tzinfo=datetime.timezone.utc
)
# microseconds round half to even; zone offsets are whole seconds, so the field is zone-independent
assert datetime.datetime.fromtimestamp(0.0000005).microsecond == 0
assert datetime.datetime.fromtimestamp(0.0000015).microsecond == 2
assert datetime.datetime.fromtimestamp(0.0000025).microsecond == 2
_ist = datetime.timezone(datetime.timedelta(hours=5, minutes=30), 'IST')
_dt = datetime.datetime.fromtimestamp(1700000000, tz=_ist)
assert repr(_dt) == (
    "datetime.datetime(2023, 11, 15, 3, 43, 20, tzinfo=datetime.timezone(datetime.timedelta(seconds=19800), 'IST'))"
)
assert _dt.tzinfo is _ist
assert _dt.timestamp() == 1700000000.0
assert datetime.datetime.fromtimestamp(1700000000.5, datetime.timezone.utc).timestamp() == 1700000000.5
# a classmethod, so an instance reaches it too
assert datetime.datetime(2020, 1, 1).fromtimestamp(0, datetime.timezone.utc) == datetime.datetime(
    1970, 1, 1, tzinfo=datetime.timezone.utc
)

for _bad, _exc, _msg in [
    (('x',), TypeError, 'must be real number, not str'),
    ((None,), TypeError, 'must be real number, not NoneType'),
    ((1e20,), OverflowError, 'timestamp out of range for platform time_t'),
    ((2**63,), OverflowError, 'timestamp out of range for platform time_t'),
    ((float('inf'),), OverflowError, 'timestamp out of range for platform time_t'),
    ((float('nan'),), ValueError, 'Invalid value NaN (not a number)'),
    ((1, 5), TypeError, "tzinfo argument must be None or of a tzinfo subclass, not type 'int'"),
    ((), TypeError, "fromtimestamp() missing required argument 'timestamp' (pos 1)"),
    ((1, 2, 3), TypeError, 'fromtimestamp() takes at most 2 arguments (3 given)'),
]:
    try:
        datetime.datetime.fromtimestamp(*_bad)
        assert False, 'expected an error'
    except _exc as e:
        assert str(e) == _msg

try:
    datetime.datetime.fromtimestamp(1, datetime.timezone.utc, tz=datetime.timezone.utc)
    assert False, 'expected TypeError'
except TypeError as e:
    assert str(e) == 'fromtimestamp() takes at most 2 arguments (3 given)'

for _bad, _exc, _msg in [
    (('x',), TypeError, 'must be real number, not str'),
    ((1e20,), OverflowError, 'timestamp out of range for platform time_t'),
    ((), TypeError, 'date.fromtimestamp() takes exactly one argument (0 given)'),
    ((1, 2), TypeError, 'date.fromtimestamp() takes exactly one argument (2 given)'),
]:
    try:
        datetime.date.fromtimestamp(*_bad)
        assert False, 'expected an error'
    except _exc as e:
        assert str(e) == _msg

try:
    datetime.date.fromtimestamp(ts=1)
    assert False, 'expected TypeError'
except TypeError as e:
    assert str(e) == 'date.fromtimestamp() takes no keyword arguments'

# === fromisoformat is positional-only ===
for _call, _msg in [
    (lambda: datetime.date.fromisoformat(date_string='2020-01-01'), 'date.fromisoformat() takes no keyword arguments'),
    (
        lambda: datetime.datetime.fromisoformat(date_string='2020-01-01'),
        'datetime.fromisoformat() takes no keyword arguments',
    ),
    (lambda: datetime.time.fromisoformat(time_string='10:00'), 'time.fromisoformat() takes no keyword arguments'),
]:
    try:
        _call()
        assert False, 'expected TypeError'
    except TypeError as e:
        assert str(e) == _msg

# === toordinal and fromordinal ===
# Boundary checks
d_min = datetime.date(1, 1, 1)
assert d_min.toordinal() == 1
assert datetime.date.fromordinal(1) == d_min

d_max = datetime.date(9999, 12, 31)
assert d_max.toordinal() == 3652059
assert datetime.date.fromordinal(3652059) == d_max

# Known historical / epoch dates
d_epoch = datetime.date(1970, 1, 1)
assert d_epoch.toordinal() == 719163
assert datetime.date.fromordinal(719163) == d_epoch

d_leap = datetime.date(2024, 2, 29)
assert d_leap.toordinal() == 738945
assert datetime.date.fromordinal(738945) == d_leap

# datetime equivalents (ignore time, midnight returned)
dt_min = datetime.datetime(1, 1, 1, 0, 0, 0)
assert dt_min.toordinal() == 1
assert datetime.datetime.fromordinal(1) == dt_min

dt_with_time = datetime.datetime(2024, 2, 29, 15, 30, 45, 123456)
assert dt_with_time.toordinal() == 738945
assert datetime.datetime.fromordinal(738945) == datetime.datetime(2024, 2, 29, 0, 0, 0)

# Calling fromordinal through instance
assert d_epoch.fromordinal(1) == d_min
assert dt_with_time.fromordinal(1) == dt_min

# __index__ coercion
assert datetime.date.fromordinal(True) == d_min


class _Ordinal:
    def __index__(self):
        return 738945


assert datetime.date.fromordinal(_Ordinal()) == d_leap
assert datetime.datetime.fromordinal(_Ordinal()) == datetime.datetime(2024, 2, 29)

# Error: ordinal < 1
for invalid_ord in (0, -1, -100):
    try:
        datetime.date.fromordinal(invalid_ord)
        assert False, f'expected ValueError for {invalid_ord}'
    except ValueError as e:
        assert str(e) == 'ordinal must be >= 1'

    try:
        datetime.datetime.fromordinal(invalid_ord)
        assert False, f'expected ValueError for {invalid_ord}'
    except ValueError as e:
        assert str(e) == 'ordinal must be >= 1'

# Error: ordinal > 3652059 (within i32)
try:
    datetime.date.fromordinal(3652060)
    assert False
except ValueError as e:
    assert str(e) == 'year must be in 1..9999, not 10000'

try:
    datetime.datetime.fromordinal(10000000)
    assert False
except ValueError as e:
    assert str(e) == 'year must be in 1..9999, not 27380'

try:
    datetime.date.fromordinal(2147483647)
    assert False
except ValueError as e:
    assert str(e) == 'year must be in 1..9999, not 5879611'

# Error: i32 overflow on 64-bit platform
if sys.platform != 'win32' and sys.maxsize > 2**32:
    try:
        datetime.date.fromordinal(2**31)
        assert False
    except OverflowError as e:
        assert str(e) == 'Python int too large to convert to C int'

    try:
        datetime.date.fromordinal(-(2**31) - 1)
        assert False
    except OverflowError as e:
        assert str(e) == 'Python int too large to convert to C int'

# Error: BigInt overflow
try:
    datetime.date.fromordinal(2**63)
    assert False
except OverflowError as e:
    assert str(e) == 'Python int too large to convert to C int'

# Error: Wrong argument types
for bad_arg in (1.0, '738945', None):
    try:
        datetime.date.fromordinal(bad_arg)
        assert False
    except TypeError as e:
        assert 'cannot be interpreted as an integer' in str(e)

# Error: Keyword arguments rejected
try:
    datetime.date.fromordinal(ordinal=1)
    assert False
except TypeError as e:
    assert str(e) == 'date.fromordinal() takes no keyword arguments'

try:
    datetime.datetime.fromordinal(ordinal=1)
    assert False
except TypeError as e:
    assert str(e) == 'datetime.fromordinal() takes no keyword arguments'

# Error: Arity checks
try:
    datetime.date.fromordinal()
    assert False
except TypeError as e:
    assert str(e) == 'date.fromordinal() takes exactly one argument (0 given)'

try:
    datetime.date.fromordinal(1, 2)
    assert False
except TypeError as e:
    assert str(e) == 'date.fromordinal() takes exactly one argument (2 given)'

try:
    datetime.datetime.fromordinal()
    assert False
except TypeError as e:
    assert str(e) == 'datetime.fromordinal() takes exactly one argument (0 given)'

try:
    datetime.datetime.fromordinal(1, 2)
    assert False
except TypeError as e:
    assert str(e) == 'datetime.fromordinal() takes exactly one argument (2 given)'

try:
    datetime.date(2020, 1, 1).toordinal(1)
    assert False
except TypeError as e:
    assert str(e) == 'date.toordinal() takes no arguments (1 given)'

try:
    datetime.datetime(2020, 1, 1).toordinal(1)
    assert False
except TypeError as e:
    assert str(e) == 'date.toordinal() takes no arguments (1 given)'

# === isocalendar ===
_iso_calendar = datetime.date(2024, 5, 6).isocalendar()
assert _iso_calendar == (2024, 19, 1)
assert (_iso_calendar.year, _iso_calendar.week, _iso_calendar.weekday) == (2024, 19, 1)
assert repr(_iso_calendar) == 'datetime.IsoCalendarDate(year=2024, week=19, weekday=1)'
assert datetime.datetime(2024, 5, 6, 12, 30).isocalendar() == _iso_calendar

# ISO week years can differ from the calendar year.
assert datetime.date(2020, 12, 31).isocalendar() == (2020, 53, 4)
assert datetime.date(2021, 1, 1).isocalendar() == (2020, 53, 5)
assert datetime.date(2019, 12, 30).isocalendar() == (2020, 1, 1)
assert datetime.date(1, 1, 1).isocalendar() == (1, 1, 1)
assert datetime.date(9999, 12, 31).isocalendar() == (9999, 52, 5)

for _date in (
    datetime.date(2024, 5, 6),
    datetime.datetime(2024, 5, 6, 23, 59),
):
    try:
        _date.isocalendar(1)
        assert False, 'expected TypeError'
    except TypeError as e:
        assert str(e) == 'date.isocalendar() takes no arguments (1 given)'
