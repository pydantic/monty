from datetime import date, datetime, timedelta, timezone


def _raises(func, *args, **kwargs):
    try:
        func(*args, **kwargs)
    except Exception as e:
        return type(e).__name__ + ': ' + str(e)
    return 'no error'


# === utcfromtimestamp() ===
assert repr(datetime.utcfromtimestamp(0)) == 'datetime.datetime(1970, 1, 1, 0, 0)'
assert repr(datetime.utcfromtimestamp(1.5)) == 'datetime.datetime(1970, 1, 1, 0, 0, 1, 500000)'
assert datetime.utcfromtimestamp(0).tzinfo is None
assert repr(datetime.utcfromtimestamp(True)) == 'datetime.datetime(1970, 1, 1, 0, 0, 1)'

# epoch milliseconds from an API, divided down
assert repr(datetime.utcfromtimestamp(1762546800123 / 1000)) == 'datetime.datetime(2025, 11, 7, 20, 20, 0, 123000)'
assert repr(datetime.utcfromtimestamp(1762546800000 / 1000)) == 'datetime.datetime(2025, 11, 7, 20, 20)'
assert repr(datetime.utcfromtimestamp(1e12 / 1000)) == 'datetime.datetime(2001, 9, 9, 1, 46, 40)'

# microseconds round half to even
assert datetime.utcfromtimestamp(0.0000005).microsecond == 0
assert datetime.utcfromtimestamp(0.0000015).microsecond == 2
assert datetime.utcfromtimestamp(0.0000025).microsecond == 2
assert datetime.utcfromtimestamp(-0.0000005) == datetime(1970, 1, 1)
assert datetime.utcfromtimestamp(1762546800.1234565).microsecond == 123456
assert datetime.utcfromtimestamp(1762546800.1234575).microsecond == 123457
assert datetime.utcfromtimestamp(86399.9999996) == datetime(1970, 1, 2)


class _Index:
    def __index__(self):
        return 86400


assert datetime.utcfromtimestamp(_Index()) == datetime(1970, 1, 2)


# usable through an instance, as a classmethod is
assert datetime(2020, 1, 1).utcfromtimestamp(5) == datetime(1970, 1, 1, 0, 0, 5)

# arguments
assert (
    _raises(lambda: datetime.utcfromtimestamp())
    == 'TypeError: datetime.utcfromtimestamp() takes exactly one argument (0 given)'
)
assert (
    _raises(lambda *a, **k: datetime.utcfromtimestamp(*a, **k), 1, 2)
    == 'TypeError: datetime.utcfromtimestamp() takes exactly one argument (2 given)'
)
assert (
    _raises(lambda *a, **k: datetime.utcfromtimestamp(*a, **k), timestamp=1)
    == 'TypeError: datetime.utcfromtimestamp() takes no keyword arguments'
)

# === utcnow() ===
_now = datetime.utcnow()
assert _now.tzinfo is None
assert _now.year >= 2024
assert abs(datetime.now(timezone.utc).replace(tzinfo=None) - _now) < timedelta(minutes=5)
assert _raises(lambda *a: datetime.utcnow(*a), 1) == 'TypeError: datetime.utcnow() takes no arguments (1 given)'

# === fromisocalendar() ===
assert repr(date.fromisocalendar(2026, 45, 6)) == 'datetime.date(2026, 11, 7)'
assert repr(datetime.fromisocalendar(2026, 45, 6)) == 'datetime.datetime(2026, 11, 7, 0, 0)'
assert date.fromisocalendar(2020, 53, 7) == date(2021, 1, 3)
assert date.fromisocalendar(2026, 53, 4) == date(2026, 12, 31)
assert date.fromisocalendar(2009, 1, 1) == date(2008, 12, 29)
assert date.fromisocalendar(1, 1, 1) == date(1, 1, 1)
assert date.fromisocalendar(9999, 52, 5) == date(9999, 12, 31)
assert date.fromisocalendar(year=2026, week=1, day=1) == date(2025, 12, 29)
assert date.fromisocalendar(2026, 1, day=1) == date(2025, 12, 29)
assert date.fromisocalendar(True, 1, 1) == date(1, 1, 1)
assert date(2020, 1, 1).fromisocalendar(2026, 45, 6) == date(2026, 11, 7)
for _day in [date(2026, 12, 31), date(2027, 1, 1), date(2020, 12, 31), date(2021, 1, 3), date(2008, 12, 29)]:
    assert date.fromisocalendar(*_day.isocalendar()) == _day

for _args, _msg in [
    ((2021, 53, 1), 'ValueError: Invalid week: 53'),
    ((2026, 54, 1), 'ValueError: Invalid week: 54'),
    ((2026, 0, 1), 'ValueError: Invalid week: 0'),
    ((2026, -1, 1), 'ValueError: Invalid week: -1'),
    ((2026, 1, 0), 'ValueError: Invalid weekday: 0 (range is [1, 7])'),
    ((2026, 1, 8), 'ValueError: Invalid weekday: 8 (range is [1, 7])'),
    ((2026, 0, 0), 'ValueError: Invalid week: 0'),
    ((0, 1, 1), 'ValueError: year must be in 1..9999, not 0'),
    ((-1, 1, 1), 'ValueError: year must be in 1..9999, not -1'),
    ((10000, 1, 1), 'ValueError: year must be in 1..9999, not 10000'),
    ((9999, 53, 1), 'ValueError: Invalid week: 53'),
    ((9999, 52, 7), 'ValueError: year must be in 1..9999, not 10000'),
    ((2**40, 1, 1), 'OverflowError: Python int too large to convert to C int'),
    ((2026, 2**40, 1), 'OverflowError: Python int too large to convert to C int'),
    ((2026, 1, 2**40), 'OverflowError: Python int too large to convert to C int'),
    ((1.5, 1, 1), "TypeError: 'float' object cannot be interpreted as an integer"),
    ((2026, '1', 1), "TypeError: 'str' object cannot be interpreted as an integer"),
    ((2026, 1), "TypeError: fromisocalendar() missing required argument 'day' (pos 3)"),
    ((2026, 1, 1, 1), 'TypeError: fromisocalendar() takes at most 3 arguments (4 given)'),
]:
    assert _raises(lambda *a: date.fromisocalendar(*a), *_args) == _msg
    assert _raises(lambda *a: datetime.fromisocalendar(*a), *_args) == _msg
