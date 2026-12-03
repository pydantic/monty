import itertools
from collections import deque, namedtuple

# === Truth from a native length, without a __bool__ attribute ===
Empty = namedtuple('Empty', '')
Point = namedtuple('Point', 'x')
for empty, full in [
    ([], [1]),
    ((), (1,)),
    ({}, {'x': 1}),
    (set(), {1}),
    (frozenset(), frozenset({1})),
    (deque(), deque([1])),
    (Empty(), Point(1)),
    ({}.keys(), {'x': 1}.keys()),
    ({}.items(), {'x': 1}.items()),
    ({}.values(), {'x': 1}.values()),
    (b'', b'x'),
    (bytes(0), bytes(20)),
]:
    assert bool(empty) is False
    assert bool(full) is True
    assert hasattr(full, '__bool__') is False

# === Boolean 'and' operator ===
# returns first falsy value, or last value if all truthy
assert (5 and 3) == 3
assert (0 and 3) == 0
assert (1 and 2 and 3) == 3

# === Boolean 'or' operator ===
# returns first truthy value, or last value if all falsy
assert (5 or 3) == 5
assert (0 or 3) == 3
assert (0 or 0 or 3) == 3

# === Boolean 'not' operator ===
assert (not 5) == False
assert (not 0) == True
assert (not None) == True

# === Complex boolean expressions ===
assert ((1 and 2) or (3 and 0)) == 2
assert (not (0 and 1)) == True

# === Mixed boolean and integer bitwise operators ===
# Mixing bool and int uses integer bitwise operations.
assert type(True & 1) == int
assert type(1 | False) == int
assert type(True ^ 1) == int

# === bool is accepted wherever an integer argument is ===
# `bool` is an `int` subclass in CPython, so every "cannot be interpreted as an
# integer" consumer takes it directly.
assert list(range(True)) == [0]
assert list(range(False, True)) == [0]
assert list(range(False, True, True)) == [0]
assert 'x'.center(True) == 'x'
assert 'x'.ljust(True) == 'x'
assert 'x'.rjust(True) == 'x'
assert 'abcabc'.find('b', True) == 1
assert b'abcabc'.find(b'b', True) == 1
assert 'a\tb'.expandtabs(True) == 'a b'
assert list(itertools.repeat('x', True)) == ['x']
assert round(1.234, True) == 1.2

# The same holds for indexing and slicing, which take a separate path.
assert [10, 20, 30][True] == 20
assert [10, 20, 30][False] == 10
assert [1, 2, 3, 4][True:] == [2, 3, 4]
assert [1, 2, 3, 4][:True] == [1]
