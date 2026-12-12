# operator is vendored from CPython's own source; see crates/monty/stdlib/
import operator
import operator as again
import sys
from operator import attrgetter, itemgetter, methodcaller

is_monty = sys.platform == 'monty'

# === Module identity and metadata ===
assert operator is again
assert operator.__name__ == 'operator'
assert 'itemgetter' in operator.__all__
assert len(operator.__all__) == 57
if is_monty:
    assert operator.__file__ == '<stdlib>/operator.py'

ns = {}
exec('from operator import *', ns)
assert sorted(k for k in ns if k != '__builtins__') == sorted(operator.__all__)

# === Dunder aliases are the plain functions ===
assert operator.__add__ is operator.add
assert operator.__invert__ is operator.invert
assert operator.__iconcat__ is operator.iconcat
assert operator.__imatmul__ is operator.imatmul
assert operator.__call__ is operator.call

# === Comparison and logical functions ===
assert operator.lt(1, 2) is True
assert operator.le(2, 2) is True
assert operator.eq('a', 'a') is True
assert operator.ne(1, 1.0) is False
assert operator.ge([1, 2], [1]) is True
assert operator.gt(1, 2) is False
assert operator.not_([]) is True
assert operator.truth('x') is True
assert operator.truth(0) is False
a = [1]
assert operator.is_(a, a) is True
assert operator.is_not(a, [1]) is True
assert operator.is_none(None) is True
assert operator.is_not_none(0) is True
try:
    operator.lt(1, 'a')
    assert False, 'expected TypeError'
except TypeError as exc:
    assert str(exc) == "'<' not supported between instances of 'int' and 'str'"

# === Arithmetic and bitwise functions ===
assert operator.abs(-4) == 4
assert operator.abs(-2.5) == 2.5
assert operator.add(2, 3) == 5
assert operator.sub(2, 3) == -1
assert operator.mul('ab', 2) == 'abab'
assert operator.truediv(7, 2) == 3.5
assert operator.floordiv(-7, 2) == -4
assert operator.mod(-7, 2) == 1
assert operator.pow(2, 10) == 1024
assert operator.neg(3) == -3
assert operator.pos(-3) == -3
assert operator.pos(True) == 1
assert operator.invert(5) == -6
assert operator.and_(0b1100, 0b1010) == 0b1000
assert operator.or_(0b1100, 0b1010) == 0b1110
assert operator.xor(0b1100, 0b1010) == 0b0110
assert operator.lshift(1, 70) == 2**70
assert operator.rshift(-16, 2) == -4
assert operator.or_({1}, {2}) == {1, 2}
assert operator.add(2**64, 1) == 18446744073709551617
try:
    operator.truediv(1, 0)
    assert False, 'expected ZeroDivisionError'
except ZeroDivisionError as exc:
    assert str(exc) == 'division by zero'
try:
    operator.add(1, 'a')
    assert False, 'expected TypeError'
except TypeError as exc:
    assert str(exc) == "unsupported operand type(s) for +: 'int' and 'str'"
try:
    operator.abs('a')
    assert False, 'expected TypeError'
except TypeError as exc:
    assert str(exc) == "bad operand type for abs(): 'str'"


class Mat:
    def __init__(self, value):
        self.value = value

    def __matmul__(self, other):
        return Mat(self.value * other.value)


assert operator.matmul(Mat(3), Mat(4)).value == 12
assert operator.imatmul(Mat(3), Mat(5)).value == 15
try:
    operator.matmul(1, 2)
    assert False, 'expected TypeError'
except TypeError as exc:
    assert str(exc) == "unsupported operand type(s) for @: 'int' and 'int'"

# === index ===
assert operator.index(7) == 7
assert operator.index(-(2**80)) == -(2**80)
assert operator.index(True) == 1
assert type(operator.index(True)) is int


class Idx:
    def __index__(self):
        return 3


assert operator.index(Idx()) == 3


class BoolIdx:
    def __index__(self):
        return True


# a `bool` from `__index__` comes back as an `int` (CPython also warns)
assert type(operator.index(BoolIdx())) is int
assert operator.index(BoolIdx()) == 1


class BadIdx:
    def __index__(self):
        return 2.5


try:
    operator.index(BadIdx())
    assert False, 'expected TypeError'
except TypeError as exc:
    assert str(exc) == 'BadIdx.__index__() must return an int, not float'

# === Sequence functions ===
assert operator.concat('py', 'thon') == 'python'
assert operator.concat([1], [2, 3]) == [1, 2, 3]
assert operator.concat((1,), (2,)) == (1, 2)
assert operator.concat(b'ab', b'c') == b'abc'
for bad in [1, 2.5, None]:
    try:
        operator.concat(bad, [1])
        assert False, 'expected TypeError'
    except TypeError as exc:
        assert str(exc) == f"'{type(bad).__name__}' object can't be concatenated"
try:
    operator.concat([1], (2,))
    assert False, 'expected TypeError'
except TypeError as exc:
    assert str(exc) == 'can only concatenate list (not "tuple") to list'

assert operator.contains([1, 2], 2) is True
assert operator.contains('abc', 'd') is False
assert operator.contains({'k': 1}, 'k') is True
assert operator.countOf([1, 2, 1, 3, 1], 1) == 3
assert operator.countOf('banana', 'a') == 3
assert operator.indexOf([4, 3, 2], 2) == 2
assert operator.indexOf('abc', 'c') == 2
nan = float('nan')
assert operator.countOf([nan, nan, 1], nan) == 2
assert operator.indexOf([1, nan], nan) == 1
try:
    operator.indexOf([1, 2], 5)
    assert False, 'expected ValueError'
except ValueError as exc:
    assert str(exc) == 'sequence.index(x): x not in sequence'

d = {'a': 1}
assert operator.getitem(d, 'a') == 1
assert operator.getitem('hello', slice(1, 3)) == 'el'
assert operator.setitem(d, 'b', 2) is None
assert d == {'a': 1, 'b': 2}
assert operator.delitem(d, 'a') is None
assert d == {'b': 2}
lst = [0, 1, 2, 3]
operator.setitem(lst, slice(1, 3), ['x'])
assert lst == [0, 'x', 3]
operator.delitem(lst, -1)
assert lst == [0, 'x']
try:
    operator.getitem(d, 'missing')
    assert False, 'expected KeyError'
except KeyError as exc:
    assert exc.args == ('missing',)
try:
    operator.getitem([], 0)
    assert False, 'expected IndexError'
except IndexError as exc:
    assert str(exc) == 'list index out of range'

# === length_hint ===
assert operator.length_hint([1, 2, 3]) == 3
assert operator.length_hint('abcd', 9) == 4
assert operator.length_hint({}) == 0
assert operator.length_hint(5) == 0
assert operator.length_hint(5, 7) == 7


class Hint:
    def __init__(self, value):
        self.value = value

    def __length_hint__(self):
        return self.value


assert operator.length_hint(Hint(4)) == 4
assert operator.length_hint(Hint(NotImplemented), 6) == 6
try:
    operator.length_hint(Hint(-1))
    assert False, 'expected ValueError'
except ValueError as exc:
    # CPython's C accelerator words this differently (see limitations/modules.md).
    if is_monty:
        assert str(exc) == '__length_hint__() should return >= 0'
    else:
        assert str(exc) == 'Hint.__length_hint__() must return a non-negative int'
try:
    operator.length_hint(Hint('x'))
    assert False, 'expected TypeError'
except TypeError as exc:
    # CPython's C accelerator words this differently (see limitations/modules.md).
    if is_monty:
        assert str(exc) == '__length_hint__ must be integer, not str'
    else:
        assert str(exc) == 'Hint.__length_hint__() must return an int, not str'
try:
    operator.length_hint([], 'x')
    assert False, 'expected TypeError'
except TypeError as exc:
    assert str(exc) == "'str' object cannot be interpreted as an integer"

# === In-place functions ===
lst = [1]
same = operator.iadd(lst, [2])
assert same is lst
assert lst == [1, 2]
same = operator.iconcat(lst, (3,))
assert same is lst
assert lst == [1, 2, 3]
same = operator.imul(lst, 2)
assert same is lst
assert lst == [1, 2, 3, 1, 2, 3]
s = {1, 2}
assert operator.ior(s, {3}) is s
assert operator.iand(s, {2, 3}) is s
assert operator.isub(s, {3}) is s
assert operator.ixor(s, {4}) is s
assert s == {2, 4}
t = (1,)
t2 = operator.iadd(t, (2,))
assert t2 == (1, 2)
assert t == (1,)
assert operator.iconcat('ab', 'c') == 'abc'
assert operator.isub(10, 3) == 7
assert operator.imul(3, 4) == 12
assert operator.itruediv(7, 2) == 3.5
assert operator.ifloordiv(7, 2) == 3
assert operator.imod(7, 4) == 3
assert operator.ipow(3, 3) == 27
assert operator.ilshift(1, 4) == 16
assert operator.irshift(16, 4) == 1
assert operator.iand(6, 3) == 2
assert operator.ior(6, 3) == 7
assert operator.ixor(6, 3) == 5
try:
    operator.iconcat(1, [2])
    assert False, 'expected TypeError'
except TypeError as exc:
    assert str(exc) == "'int' object can't be concatenated"
try:
    operator.iadd([], 1)
    assert False, 'expected TypeError'
except TypeError as exc:
    assert str(exc) == "'int' object is not iterable"

# === iconcat bypasses reflected arithmetic for lists ===
concat_calls = []


class Indexed:
    def __getitem__(self, index):
        concat_calls.append(index)
        if index == 1:
            raise IndexError
        return 7

    def __radd__(self, other):
        concat_calls.append('radd')
        return 'replacement'


class Iterable(Indexed):
    def __iter__(self):
        concat_calls.append('iter')
        return iter([8])


for source, expected, calls in [(Indexed(), [7], [0, 1]), (Iterable(), [8], ['iter'])]:
    concat_calls.clear()
    target = []
    assert operator.iconcat(target, source) is target
    assert target == expected
    assert concat_calls == calls
    concat_calls.clear()
    assert operator.iadd(target, source) == 'replacement'
    assert concat_calls == ['radd']
    assert target == expected

target = [1]
assert operator.iconcat(target, target) is target
assert target == [1, 1]


class Sequence:
    def __getitem__(self, index):
        raise IndexError

    def __iadd__(self, other):
        concat_calls.append(other)
        return self


from collections import Counter, defaultdict

concat_calls.clear()
seq = Sequence()
for invalid in (1, {}, Counter(), defaultdict(int)):
    try:
        operator.iconcat(seq, invalid)
    except TypeError as exc:
        assert str(exc) == "'Sequence' object can't be concatenated"
    else:
        assert False, 'expected TypeError'
    assert concat_calls == []
assert operator.iadd(seq, 1) is seq
assert concat_calls == [1]
assert operator.iconcat(seq, range(2)) is seq
assert concat_calls == [1, range(2)]

# === call ===
assert operator.call(len, 'abc') == 3
assert operator.call(dict, a=1) == {'a': 1}
assert operator.call(max, 1, 5, 3, key=lambda x: -x) == 1

# === itemgetter ===
assert itemgetter(1)('abc') == 'b'
assert itemgetter(0, 2)('abc') == ('a', 'c')
assert itemgetter('k')({'k': 'v'}) == 'v'
assert itemgetter(slice(1, None))([1, 2, 3]) == [2, 3]
assert itemgetter(-1)(range(5)) == 4
assert repr(itemgetter(1)) == 'operator.itemgetter(1)'
assert repr(itemgetter('a', 2)) == "operator.itemgetter('a', 2)"
rows = [('b', 2), ('a', 3), ('c', 1)]
assert sorted(rows, key=itemgetter(1)) == [('c', 1), ('b', 2), ('a', 3)]
assert sorted(rows, key=itemgetter(0), reverse=True) == [('c', 1), ('b', 2), ('a', 3)]
assert max(rows, key=itemgetter(1)) == ('a', 3)
assert list(map(itemgetter(0), rows)) == ['b', 'a', 'c']
pairs = [(1, 'b', 9), (1, 'a', 8), (0, 'z', 7)]
assert sorted(pairs, key=itemgetter(0, 1)) == [(0, 'z', 7), (1, 'a', 8), (1, 'b', 9)]
try:
    itemgetter(5)([1])
    assert False, 'expected IndexError'
except IndexError as exc:
    assert str(exc) == 'list index out of range'
try:
    itemgetter('missing')({})
    assert False, 'expected KeyError'
except KeyError as exc:
    assert exc.args == ('missing',)

# === attrgetter ===


class Node:
    def __init__(self, name, child=None):
        self.name = name
        self.child = child


tree = Node('root', Node('leaf'))
assert attrgetter('name')(tree) == 'root'
assert attrgetter('child.name')(tree) == 'leaf'
assert attrgetter('name', 'child.name')(tree) == ('root', 'leaf')
assert repr(attrgetter('name')) == "operator.attrgetter('name')"
assert repr(attrgetter('a', 'b.c')) == "operator.attrgetter('a', 'b.c')"
nodes = [Node('b'), Node('c'), Node('a')]
assert [n.name for n in sorted(nodes, key=attrgetter('name'))] == ['a', 'b', 'c']
assert attrgetter('real', 'imag')(3) == (3, 0)
try:
    attrgetter('missing')(tree)
    assert False, 'expected AttributeError'
except AttributeError as exc:
    assert str(exc) == "'Node' object has no attribute 'missing'"
try:
    attrgetter('child.child.name')(tree)
    assert False, 'expected AttributeError'
except AttributeError as exc:
    assert str(exc) == "'NoneType' object has no attribute 'name'"
try:
    attrgetter(1)
    assert False, 'expected TypeError'
except TypeError as exc:
    assert str(exc) == 'attribute name must be a string'

# === methodcaller ===
assert methodcaller('upper')('abc') == 'ABC'
assert methodcaller('split', ',')('a,b') == ['a', 'b']
assert methodcaller('split', ',', maxsplit=1)('a,b,c') == ['a', 'b,c']
assert methodcaller('get', 'x', 0)({}) == 0
assert repr(methodcaller('split', ',', maxsplit=1)) == "operator.methodcaller('split', ',', maxsplit=1)"
assert repr(methodcaller('upper')) == "operator.methodcaller('upper')"
words = ['Banana', 'apple', 'Cherry']
assert sorted(words, key=methodcaller('lower')) == ['apple', 'Banana', 'Cherry']
items = []
methodcaller('append', 5)(items)
assert items == [5]


class Greeter:
    def greet(self, name, punctuation='!'):
        return f'hi {name}{punctuation}'


assert methodcaller('greet', 'bob')(Greeter()) == 'hi bob!'
assert methodcaller('greet', 'bob', punctuation='?')(Greeter()) == 'hi bob?'
try:
    methodcaller(1)
    assert False, 'expected TypeError'
except TypeError as exc:
    assert str(exc) == 'method name must be a string'
try:
    methodcaller('missing')(Greeter())
    assert False, 'expected AttributeError'
except AttributeError as exc:
    assert str(exc) == "'Greeter' object has no attribute 'missing'"

# === Functions as callbacks ===
from functools import reduce

assert reduce(operator.mul, [1, 2, 3, 4]) == 24
assert reduce(operator.add, ['a', 'b', 'c']) == 'abc'
assert list(map(operator.add, [1, 2], [10, 20])) == [11, 22]
assert list(map(operator.neg, [1, -2])) == [-1, 2]
assert sorted([3, 1, 2], key=operator.neg) == [3, 2, 1]
assert list(filter(operator.is_not_none, [0, None, 'a'])) == [0, 'a']
