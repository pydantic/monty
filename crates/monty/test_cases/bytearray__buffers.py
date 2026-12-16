from io import BytesIO

# The separator determines the result type even when all items are mutable.
for constructor in [bytes, bytearray]:
    result = constructor(b'').join(iter([bytearray(b'ab'), bytearray(b'c')]))
    assert result == b'abc'
    assert type(result) is constructor

for value in [b'123', b'  -123 ', b'1_234']:
    assert int(bytearray(value)) == int(value)
for base, value in [(0, b'0xff'), (2, b'101'), (16, b'face')]:
    assert int(bytearray(value), base) == int(value, base)
for value in [b'1.5', b' -1.2e3 ', b'1_234.5', b'inf']:
    assert float(bytearray(value)) == float(value)
for invalid in [bytearray(b'x'), bytearray(b'\xff')]:
    try:
        float(invalid)
        assert False, 'expected ValueError'
    except ValueError as exc:
        assert str(exc) == f'could not convert string to float: {invalid!r}'
assert str(bytearray('café', 'utf-8'), 'utf-8') == 'café'
assert str(bytearray(b'\xffok'), 'ascii', 'ignore') == 'ok'
assert int.from_bytes(bytearray(b'\x01\x02'), 'big') == 258

initial = bytearray(b'abc')
with BytesIO(initial) as stream:
    initial[0] = 0
    assert stream.getvalue() == b'abc'
    assert stream.write(bytearray(b'x')) == 1
    stream.writelines([bytearray(b'y'), b'z'])
    assert stream.getvalue() == b'xyz'


class Base:
    def __index__(self):
        number[:] = b'ff'
        return 16


number = bytearray(b'10')
assert int(number, Base()) == 255


class Items:
    def __init__(self):
        self.index = -1

    def __iter__(self):
        return self

    def __next__(self):
        self.index += 1
        if self.index == 0:
            return b'prefix'
        if self.index == 1:
            return item
        if self.index == 2:
            item[:] = b'changed'
            separator[:] = b':'
            return b'end'
        raise StopIteration


item = bytearray(b'start')
separator = bytearray(b',')
assert separator.join(Items()) == b'prefix:changed:end'

# A bytes separator can stream the immutable prefix. Later callbacks can still change the next item.
item = bytearray(b'start')
assert b','.join(Items()) == b'prefix,changed,end'


# Adapted from CPython 3.14 Lib/test/test_bytes.py, ByteArrayTest.test_extended_set_del_slice.
# https://github.com/python/cpython/blob/3.14/Lib/test/test_bytes.py
indices = [None, 0, 1, 3, 19, 300, 1 << 333, -1, -2, -31, -300, -(1 << 333)]
source = list(range(32))
for start in indices:
    for stop in indices:
        for step in indices:
            if step == 0:
                continue
            key = slice(start, stop, step)
            selected = list(range(len(source)))[key]
            expected = bytearray([value for i, value in enumerate(source) if i not in selected])
            for replacement in [b'', bytearray(), []]:
                value = bytearray(source)
                alias = value
                value[key] = replacement
                assert value == expected, (start, stop, step, value)
                assert value is alias

value = bytearray(b'abc')
try:
    value[::2] = b'x'
except ValueError:
    pass
else:
    assert False
assert value == b'abc'
