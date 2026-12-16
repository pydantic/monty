import random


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


data = bytearray(b'A')
match data:
    case bytearray(subject):
        assert subject is data
    case _:
        assert False

assert random.sample(data, 1) == [65]
assert random.Random(7).sample(data, 1) == [65]
assert b'%c' % data == b'A'
assert bytearray(b'%c') % data == bytearray(b'A')


class ChangeByte:
    def __index__(self):
        data[0] = 66
        return 66


assert ChangeByte() in data
assert ChangeByte() in b'B'
assert ChangeByte() in bytes(data)
data[0] = 65
try:
    data[::0] = [ChangeByte()]
except ValueError:
    pass
else:
    assert False
assert data == b'A'


class ChangeTemplate:
    def __int__(self):
        template[-1] = 120
        return 1


template = bytearray(b'%d:%d')
result = template % (ChangeTemplate(), 16)
assert type(result) is bytearray and result == b'1:10'
template.append(33)


class Count:
    def __index__(self):
        return 3


assert bytearray(Count()) == b'\0\0\0'
a = bytearray(b'ab')
b = a
a *= Count()
assert a is b and a == b'ababab'
a *= 0
assert a is b and a == b''
a += a
assert a is b

a.extend(b'ab')
try:
    a += a
except BufferError as exc:
    assert str(exc) == 'Existing exports of data: object cannot be re-sized'
else:
    assert False
assert a is b and a == b'ab'


class Reflected:
    def __rmul__(self, other):
        return 42


a *= Reflected()
assert a == 42 and b == b'ab'
assert bytearray(b'a') * Reflected() == 42
assert Count() * bytearray(b'a') == b'aaa'
assert bytearray(b'a') * Count() == b'aaa'


class GrowBeforeRepeat:
    def __index__(self):
        a.append(99)
        return 2


a = bytearray(b'ab')
alias = a
result = a * GrowBeforeRepeat()
assert type(result) is bytearray and result == b'abcabc'
assert a is alias and a == b'abc'
a += b'd'
assert a is alias and a == b'abcd'
