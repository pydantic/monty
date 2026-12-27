from copy import copy, deepcopy

# === Mixed operations and result types ===
a = bytearray(b'abc')
assert a == b'abc' and b'abc' == a
assert bytes(a) == b'abc'
assert bytearray(b'b') in a
assert type(b'a' + a) is bytes
assert type(a + b'a') is bytearray
assert a + b'd' == bytearray(b'abcd')
assert a + bytearray(b'd') == bytearray(b'abcd')

try:
    a + 'd'
    assert False, 'expected TypeError for bytearray concat'
except TypeError as exc:
    assert str(exc) == "can't concat str to bytearray"

try:
    a + 1
    assert False, 'expected TypeError for bytearray concat'
except TypeError as exc:
    assert str(exc) == "can't concat int to bytearray"

try:
    value = bytearray(b'a')
    value += 'b'
    assert False, 'expected TypeError for bytearray +='
except TypeError as exc:
    assert str(exc) == "can't concat str to bytearray"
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
