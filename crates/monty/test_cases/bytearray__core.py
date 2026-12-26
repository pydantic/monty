from copy import copy, deepcopy

# === Mixed operations and result types ===
a = bytearray(b'abc')
assert a == b'abc' and b'abc' == a
assert bytes(a) == b'abc'
assert bytearray(b'b') in a
assert type(b'a' + a) is bytes
assert type(a + b'a') is bytearray
assert type(a.upper()) is bytearray
assert all(type(part) is bytearray for part in a.split(b'b'))
assert all(type(part) is bytearray for part in a.partition(b'b'))
assert bytearray('é', 'latin-1') == b'\xe9'
assert repr(bytearray(b"'")) == 'bytearray(b"\'")'
assert type(iter(a)).__name__ == 'bytearray_iterator'

# === Formatting ===
assert b'%b' % bytearray(b'ok') == b'ok'
assert bytearray(b'%b') % b'ok' == bytearray(b'ok')

# === Copying preserves aliases within the copy ===
b = copy(a)
c = deepcopy([a, a])
a[0] = 90
assert b == b'abc' and c[0] == b'abc' and c[0] is c[1]

# === Slice reads and writes agree with list indexing ===
for start in [None, -10, -2, 0, 2, 10]:
    for stop in [None, -10, -2, 0, 2, 10]:
        for step in [-4, -1, 1, 2]:
            key = slice(start, stop, step)
            a = bytearray(b'abcde')
            expected = list(b'abcde')
            assert a[key] == bytearray(expected[key])
            replacement = [90, 91] if step == 1 else [90] * len(expected[key])
            a[key] = replacement
            expected[key] = replacement
            assert a == bytearray(expected)
            del a[key], expected[key]
            assert a == bytearray(expected)

# === Item deletion ===
a = bytearray(b'abcde')
alias = a
del a[0]
assert a == b'bcde'
del a[-1]
assert a == b'bcd'
del a[True]
assert a == b'bd'
assert alias is a
del a[:]
assert a == b''

a = bytearray(b'abc')
for key, expected_type, expected_error in [
    (3, IndexError, 'bytearray index out of range'),
    (-4, IndexError, 'bytearray index out of range'),
    (1 << 100, IndexError, "cannot fit 'int' into an index-sized integer"),
    ('x', TypeError, 'bytearray indices must be integers or slices, not str'),
    (1.0, TypeError, 'bytearray indices must be integers or slices, not float'),
    (None, TypeError, 'bytearray indices must be integers or slices, not NoneType'),
    (slice(None, None, 0), ValueError, 'slice step cannot be zero'),
]:
    try:
        del a[key]
        assert False, 'expected an error'
    except (IndexError, TypeError, ValueError) as exc:
        assert type(exc) is expected_type
        assert str(exc) == expected_error
    assert a == b'abc'


# The bounds check uses the length left by `__index__`.
class Resize:
    def __init__(self, index, contents):
        self.index = index
        self.contents = contents

    def __index__(self):
        a[:] = self.contents
        return self.index


del a[Resize(-1, b'vwxyz')]
assert a == b'vwxy'
del a[Resize(1, b'pqr') :]
assert a == b'p'
a = bytearray(b'abc')
try:
    del a[Resize(2, b'z')]
    assert False, 'expected IndexError'
except IndexError as exc:
    assert str(exc) == 'bytearray index out of range'
assert a == b'z'


# A buffer in use by another operation cannot shrink, but an empty contiguous deletion is allowed.
class Delete:
    def __init__(self, key):
        self.key = key

    def __index__(self):
        del a[self.key]
        return 97


a = bytearray(b'abc')
assert a.find(Delete(slice(1, 1))) == 0
for key in [0, slice(1), slice(None, None, 2), slice(0, 0, 2)]:
    try:
        a.find(Delete(key))
        assert False, 'expected BufferError'
    except BufferError as exc:
        assert str(exc) == 'Existing exports of data: object cannot be re-sized'
    assert a == b'abc'

# === Bound and unbound methods ===
data = bytearray(b'a')
append = getattr(data, 'append')
append(98)
bytearray.extend(data, b'c')
assert data == b'abc'
assert append.__name__ == 'append' and append.__self__ is data
assert list(map(data.count, [97, 98, 120])) == [1, 1, 0]
assert getattr(data, 'upper')() == b'ABC'
for decode in [bytearray.fromhex, bytearray().fromhex]:
    result = list(map(decode, ['61', '62']))
    assert result == [b'a', b'b']
    assert all(type(item) is bytearray for item in result)
table = bytearray.maketrans
assert table is bytearray().maketrans
assert table.__self__ is None
assert table(b'a', b'b')[97] == 98
try:
    bytearray.append([], 1)
except TypeError:
    pass
else:
    assert False
assert data.extend('') is None
assert data == b'abc'


# Slicing returns independent mutable storage.
part = data[:]
assert type(part) is bytearray
part[0] = 88
assert data == b'abc'

for method, args, expected_error in [
    (data.insert, (0,), 'insert expected 2 arguments, got 1'),
    (data.pop, (0, 1), 'pop expected at most 1 argument, got 2'),
]:
    try:
        method(*args)
    except TypeError as exc:
        assert str(exc) == expected_error
    else:
        assert False
