import datetime
import sys

calls = []


class Index:
    def __init__(self, name, value):
        self.name = name
        self.value = value

    def __index__(self):
        calls.append(self.name)
        if self.value is None:
            raise ValueError('index conversion failed')
        return self.value


date = datetime.date(2025, 1, 1)

# Keyword order does not control protocol conversion order.
replaced = date.replace(day=Index('day', 1), month=Index('month', 2), year=Index('year', 2026))
assert replaced == datetime.date(2026, 2, 1)
assert calls == ['year', 'month', 'day']
calls.clear()

# Monty checks the call shape before any __index__ invocation.
try:
    date.replace(year=Index('year', 2026), month=Index('month', 2), bogus=1)
except TypeError as exc:
    if sys.platform == 'monty':
        assert 'bogus' in str(exc)
        assert calls == []
else:
    assert False, 'expected an invalid call shape to raise TypeError'
calls.clear()

# A failed conversion stops later conversions.
try:
    date.replace(year=Index('year', 2026), month=Index('month', None), day=Index('day', 1))
except ValueError as exc:
    assert str(exc) == 'index conversion failed'
else:
    assert False, 'expected the conversion error to propagate'
assert calls == ['year', 'month']
calls.clear()

# Calendar validation runs after all three arguments have been converted.
try:
    date.replace(year=Index('year', 2026), month=Index('month', 13), day=Index('day', 1))
except ValueError as exc:
    assert 'month' in str(exc)
else:
    assert False, 'expected invalid month to raise ValueError'
assert calls == ['year', 'month', 'day']
