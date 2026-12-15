import base64
import binascii
import hashlib
import json
import math
from collections import Counter
from copy import copy, deepcopy


class Label(int):
    pass


class Sequence(Label):
    def __new__(cls, raw):
        return super().__new__(cls, raw, 16)

    def __init__(self, raw):
        self.raw = raw


s = Sequence('2a')
assert type(s) is Sequence and isinstance(s, int) and isinstance(s, Label)
assert issubclass(Sequence, int)
assert s.raw == '2a' and int(s) == 42
assert type(int(s)) is int
assert Label() == 0 and not Label(0)
assert Label('100', base=2) == 4
assert Label.__new__ is int.__new__
assert Label(1).__new__ is int.__new__
assert super(Sequence, s).__new__ is int.__new__
assert int.__new__(Label, 3) == 3
assert type(int.__new__(Label, 3)) is Label

for n in (0, -1, 2**63 - 1, -(2**63), 2**63, -(2**63) - 1, 2**100 + 11, 1267650600228229401496703205376):
    x = Label(n)
    x.note = 'example'
    assert int(x) == n
    assert repr(x) == repr(n) and str(x) == str(n)
    assert bool(x) == bool(n) and float(x) == float(n)
    assert hash(x) == hash(n) and {x: 42}[n] == 42
    assert x == n and n == x and Label(n) == x
    assert x < n + 1 and n - 1 < x
    assert x + 3 == n + 3 and 3 + x == n + 3
    assert x * 3 == n * 3 and 3 * x == n * 3
    assert x - 3 == n - 3 and 3 - x == 3 - n
    assert x // 3 == n // 3 and x % 3 == n % 3
    assert (x & 255) == (n & 255) and (x >> 2) == (n >> 2)
    assert abs(x) == abs(n) and ~x == ~n and -x == -n
    assert +x == n and type(+x) is int
    assert round(x, -1) == round(n, -1)
    assert format(x, 'x') == format(n, 'x')
    assert x.bit_length() == n.bit_length() and int.bit_count(x) == n.bit_count()
    assert x.as_integer_ratio() == (n, 1)
    assert x.real == n and type(x.real) is int
    assert x.imag == 0 and x.numerator == n and x.denominator == 1
    method = x.bit_length
    assert method() == n.bit_length()
    for duplicate in (copy(x), deepcopy(x)):
        assert type(duplicate) is Label and duplicate is not x
        assert duplicate == n and duplicate.note == 'example'

assert pow(Label(3), Label(5), Label(7)) == 5
assert Label(3) + Label(2**90) == 2**90 + 3
assert Label(3) * Label(2**90) == 3 * 2**90
assert [1, 2, 3][Label(1)] == 2
assert 'ab' * Label(2) == 'abab'


class SizedLabel(Label):
    def __len__(self):
        return 1


class AlwaysTrue(SizedLabel):
    def __bool__(self):
        return True


assert len(SizedLabel(0)) == 1
assert not SizedLabel(0)
assert AlwaysTrue(0)


class Offset(Label):
    def __int__(self):
        return 99

    def __index__(self):
        return 7

    def __radd__(self, other):
        return other, self

    def __repr__(self):
        return 'offset'


offset = Offset(2)
assert int(offset) == 99 and hex(offset) == '0x2'
assert repr(offset) == 'offset' and format(offset, '') == 'offset'
answer = 4 + offset
assert answer[0] == 4 and answer[1] is offset
assert Label(4) + offset == (4, offset)
assert list(Counter(a=offset).elements()) == ['a', 'a']
assert Counter(a=4, b=3, c=2).most_common(offset) == [('a', 4), ('b', 3)]
assert binascii.crc32(b'abc', offset) == binascii.crc32(b'abc', 2)
assert hashlib.blake2b(b'abc', digest_size=offset, node_offset=Label(2**63)).digest() == hashlib.blake2b(
    b'abc', digest_size=2, node_offset=2**63
).digest()
assert base64.a85encode(b'abc', wrapcol=Label(2)) == base64.a85encode(b'abc', wrapcol=2)
try:
    base64.a85encode(b'abc', wrapcol=Label(2**90))
except OverflowError as exc:
    assert str(exc) == 'Python int too large for C size_t'
else:
    raise AssertionError('wrapcol must fit in size_t')
assert math.ldexp(0.5, offset) == 2.0
assert math.ldexp(1.0, Label(-(10**100))) == 0.0


class Declines(int):
    def __radd__(self, other):
        return NotImplemented

    def __eq__(self, other):
        return NotImplemented

    def __float__(self):
        return 2.5


assert 3 + Declines(4) == 7
assert 4 == Declines(4) and Declines(4) == 4
assert math.sin(Declines(0)) == math.sin(2.5)
assert math.log(Declines(1)) == 0.0

for constructor, arguments in ((object.__new__, (Label,)), (int.__new__, (object,)), (int.__new__, (bool,))):
    try:
        constructor(*arguments)
    except TypeError:
        pass
    else:
        raise AssertionError('incompatible constructor')

assert pow(3, 5, Label(7)) == 5
assert json.dumps({offset: offset}) == '{"2": 2}'
assert math.log(Label(10**400)) == math.log(10**400)
assert math.sin(Label(1)) == math.sin(1)
assert math.gcd(Label(8), Label(12)) == 4


class Other(int):
    pass


class Plain:
    pass


x = Label(3)
x.__class__ = Other
assert type(x) is Other and x == 3
for obj, cls in ((x, Plain), (Plain(), Label)):
    try:
        obj.__class__ = cls
    except TypeError:
        pass
    else:
        raise AssertionError('incompatible instance layouts')


class Mixin:
    def __add__(self, other):
        return 99

    def bit_length(self):
        return 100

    def tag(self):
        return 'tag'


class IntFirst(int, Mixin):
    pass


class MixinFirst(Mixin, int):
    pass


assert IntFirst(3) + 1 == 4 and IntFirst(3).bit_length() == 2
assert MixinFirst(3) + 1 == 99 and MixinFirst(3).bit_length() == 100
assert IntFirst(3).tag() == 'tag'


class OverrideBitLength(int):
    def bit_length(self):
        return super().bit_length() + 1


assert OverrideBitLength(8).bit_length() == 5


class Shadow(Label):
    real = 'shadowed'


shadow = Shadow(7)
shadow.real = 42
shadow.__class__ = Label
assert shadow.real == 7


class InspectOperands(Label):
    def __pow__(self, other, modulus=None):
        return self, other, modulus

    def __add__(self, other):
        return NotImplemented


base = InspectOperands(2)
exponent = Label(3)
modulus = Label(5)
a, b, c = pow(base, exponent, modulus)
assert a is base and b is exponent and c is modulus
assert base + offset == (base, offset)
assert (base + offset)[0] is base
