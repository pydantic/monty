import itertools

# === Types ===
z = zip([1, 2], 'ab')
assert type(z) is zip
assert type(z).__name__ == 'zip'
assert isinstance(z, zip)
assert iter(z) is z
assert z.__iter__() is z
assert repr(z).startswith('<zip object at 0x')
e = enumerate('abc', 5)
assert type(e) is enumerate
assert type(e).__name__ == 'enumerate'
assert isinstance(e, enumerate)
assert iter(e) is e
assert repr(e).startswith('<enumerate object at 0x')
assert zip.__name__ == 'zip'
assert enumerate.__name__ == 'enumerate'
assert repr(enumerate[int]) == 'enumerate[int]'

# === One pass only ===
assert next(z) == (1, 'a')
assert z.__next__() == (2, 'b')
assert next(z, 'done') == 'done'
assert list(z) == []
assert list(e) == [(5, 'a'), (6, 'b'), (7, 'c')]
assert list(e) == []

# === Not sequences ===
try:
    len(zip([1]))
    assert False, 'expected len(zip) to fail'
except TypeError as exc:
    assert str(exc) == "object of type 'zip' has no len()"

try:
    zip([1])[0]
    assert False, 'expected zip indexing to fail'
except TypeError as exc:
    assert str(exc) == "'zip' object is not subscriptable"

try:
    len(enumerate([1]))
    assert False, 'expected len(enumerate) to fail'
except TypeError as exc:
    assert str(exc) == "object of type 'enumerate' has no len()"

try:
    enumerate([1])[0]
    assert False, 'expected enumerate indexing to fail'
except TypeError as exc:
    assert str(exc) == "'enumerate' object is not subscriptable"

# === Laziness ===
assert next(enumerate(itertools.count())) == (0, 0)
assert next(zip(itertools.count(), itertools.count(5))) == (0, 5)

# a spent zip is not latched: the next call draws from the first source again
src = iter([1, 2, 3, 4])
z = zip(src, [10])
assert next(z) == (1, 10)
assert next(z, None) is None
assert next(src) == 3
assert next(z, None) is None
assert list(src) == []


# a source that raises does not end the zip
class Flaky:
    def __init__(self):
        self.n = 0

    def __iter__(self):
        return self

    def __next__(self):
        self.n += 1
        if self.n > 3:
            raise StopIteration
        if self.n == 2:
            raise ValueError('boom')
        return self.n


z = zip(Flaky(), 'abcd')
assert next(z) == (1, 'a')
try:
    next(z)
    assert False, 'expected the source error'
except ValueError as exc:
    assert str(exc) == 'boom'
assert next(z) == (3, 'b')
assert next(z, None) is None

# === Mutation during the loop is seen ===
d = {1: 2, 3: 4}
try:
    for i, k in enumerate(d):
        d[k + 100] = i
    assert False, 'expected the dict mutation to be detected'
except RuntimeError as exc:
    assert str(exc) == 'dictionary changed size during iteration'

xs = [1, 2, 3]
seen = []
for i, x in enumerate(xs):
    if i < 3:
        xs.append(x * 10)
    seen.append((i, x))
assert seen == [(0, 1), (1, 2), (2, 3), (3, 10), (4, 20), (5, 30)]

# === zip arguments ===
assert list(zip()) == []
assert list(zip(strict=True)) == []
assert list(zip([1, 2, 3])) == [(1,), (2,), (3,)]
assert list(zip([], strict=1)) == []
assert list(zip([1, 2], [3, 4], strict=True)) == [(1, 3), (2, 4)]
assert dict(zip('abc', range(3))) == {'a': 0, 'b': 1, 'c': 2}
assert sorted(zip('ba', [1, 2])) == [('a', 2), ('b', 1)]
assert [a + b for a, b in zip('xy', 'zw')] == ['xz', 'yw']


def zip_error(*iterables):
    try:
        list(zip(*iterables, strict=True))
    except ValueError as exc:
        return str(exc)
    return None


assert zip_error([1, 2], [3]) == 'zip() argument 2 is shorter than argument 1'
assert zip_error([1], [3, 4]) == 'zip() argument 2 is longer than argument 1'
assert zip_error([1], [2], [3, 4]) == 'zip() argument 3 is longer than arguments 1-2'
assert zip_error([1, 2], [2, 3], [3]) == 'zip() argument 3 is shorter than arguments 1-2'

try:
    zip(1)
    assert False, 'expected zip(1) to fail'
except TypeError as exc:
    assert str(exc) == "'int' object is not iterable"

try:
    zip([1], strict=True, x=1)
    assert False, 'expected two keywords to fail'
except TypeError as exc:
    assert str(exc) == 'zip() takes at most 1 keyword argument (2 given)'

# === enumerate arguments ===
assert list(enumerate('ab', start=True)) == [(1, 'a'), (2, 'b')]
assert list(enumerate(iterable='ab', start=2)) == [(2, 'a'), (3, 'b')]
assert list(enumerate('ab', 2**63 - 1)) == [(9223372036854775807, 'a'), (9223372036854775808, 'b')]
assert list(enumerate('ab', 2**70)) == [(2**70, 'a'), (2**70 + 1, 'b')]
assert list(enumerate('ab', -(2**70))) == [(-(2**70), 'a'), (1 - 2**70, 'b')]

try:
    enumerate('ab', 1.5)
    assert False, 'expected a float start to fail'
except TypeError as exc:
    assert str(exc) == "'float' object cannot be interpreted as an integer"

# `start` is checked before the iterable
try:
    enumerate(5, 'x')
    assert False, 'expected a str start to fail'
except TypeError as exc:
    assert str(exc) == "'str' object cannot be interpreted as an integer"

try:
    enumerate(5)
    assert False, 'expected enumerate(5) to fail'
except TypeError as exc:
    assert str(exc) == "'int' object is not iterable"


# === Generators as sources ===
def gen():
    yield 1
    yield 2


assert list(zip(gen(), gen())) == [(1, 1), (2, 2)]
assert list(enumerate(gen())) == [(0, 1), (1, 2)]
assert sum(i * v for i, v in enumerate(gen())) == 2
