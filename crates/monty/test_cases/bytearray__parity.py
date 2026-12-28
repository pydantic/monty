class Items:
    def __init__(self):
        self.i = 0

    def __iter__(self):
        return self

    def __next__(self):
        self.i += 1
        if self.i > 3:
            raise StopIteration
        return 256 if self.i == 2 else 65


for method in ['constructor', 'extend', 'slice']:
    it = Items()
    a = bytearray(b'x')
    try:
        if method == 'constructor':
            bytearray(it)
        elif method == 'extend':
            a.extend(it)
        else:
            a[:] = it
    except ValueError as exc:
        assert str(exc) == 'byte must be in range(0, 256)'
    else:
        assert False
    assert it.i == 2 and a == b'x'


# A callback in a mixed list can change the remaining input during iteration.
class GrowSource:
    def __index__(self):
        source.append(67)
        return 66


source = [65, GrowSource()]
assert bytearray(source) == b'ABC'
assert len(source) == 3
assert bytearray((0, 127, 255)) == b'\x00\x7f\xff'
assert bytearray([True, False]) == b'\x01\x00'
assert bytearray((65, True, 255, False)) == b'A\x01\xff\x00'

a = bytearray(b'x')
try:
    a.extend([65, 256, GrowSource()])
except ValueError as exc:
    assert str(exc) == 'byte must be in range(0, 256)'
else:
    assert False
assert a == b'x' and len(source) == 3

# Matches on both sides of the 64 KiB scan boundary, including a partial final chunk.
for data in [b'a' * 65_535 + b'bb', bytearray(b'a' * 65_535 + b'bb')]:
    assert data.count(b'b') == 2
    assert data.count(98, 0, -1) == 1
    assert data.count(b'bb') == 1
    assert data.count(b'') == len(data) + 1

for value in ['41 42', b'41 42', bytearray(b'41\t42')]:
    assert bytearray.fromhex(value) == b'AB'
    assert bytearray().fromhex(value) == b'AB'
for value in ['aa\u00a0bb', 'aa\x85bb', b'\xff']:
    try:
        bytearray.fromhex(value)
    except ValueError:
        pass
    else:
        assert False

for size in [-1, 0, 1, 4, 8]:
    a = bytearray(b'a\tb\n\tc\r\td')
    expected = (
        b'ab\nc\rd'
        if size <= 0
        else b'a' + b' ' * (size - 1 % size) + b'b\n' + b' ' * size + b'c\r' + b' ' * size + b'd'
    )
    assert a.expandtabs(tabsize=size) == expected
    assert isinstance(a.expandtabs(size), bytearray)

table = bytearray.maketrans(b'ab', bytearray(b'xy'))
assert isinstance(table, bytes) and len(table) == 256
assert bytearray(b'aabbcc').translate(table) == b'xxyycc'
assert bytearray(b'aabbcc').translate(table, delete=b'b') == b'xxcc'
assert bytearray(b'aabbcc').translate(None, b'b') == b'aacc'
assert bytearray().maketrans(b'a', b'b') == bytearray.maketrans(b'a', b'b')
