class Decline:
    calls = 0

    def __radd__(self, other):
        self.calls += 1
        return NotImplemented


rhs = Decline()
data = bytearray(b'abc')
try:
    data += rhs
except TypeError:
    pass
else:
    assert False
assert rhs.calls == 1


class IndexIterable:
    def __index__(self):
        raise TypeError

    def __iter__(self):
        return iter([65])


assert bytearray(IndexIterable()) == b'A'
try:
    data[1:2] = IndexIterable()
except TypeError:
    pass
else:
    assert False
assert data == b'abc'

sep = bytearray(b'b')
for part in (b'abc'.partition(sep), b'abc'.rpartition(sep)):
    assert part[1] is sep
for part in (data.partition(sep), data.rpartition(sep)):
    assert part[1] == sep and part[1] is not sep

assert data.replace(b'a', b'x', count=1) == b'xbc'
try:
    data.replace(old=b'a', new=b'x')
except TypeError:
    pass
else:
    assert False

it = data.__iter__()
assert it.__iter__() is it
assert it.__next__() == 97
data[1] = 68
assert list(it) == [68, 99]
data.append(69)
assert next(it, None) is None
