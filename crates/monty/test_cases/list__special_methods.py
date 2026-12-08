make = [].__new__
assert make is list.__new__
assert make.__self__ is list
assert make.__name__ == '__new__'
assert make.__qualname__ == 'list.__new__'
assert make(list, [42]) == []

items = list.__new__(list, [1])
assert items == []
assert list.__init__(items, (1, 2)) is None
assert list.__len__(items) == 2
assert next(list.__iter__(items)) == 1
assert list.__getitem__(items, -1) == 2
assert items.__getitem__(-1) == 2
try:
    list.__getitem__(items, key=[0])
    assert False
except TypeError as exc:
    assert str(exc) == 'list.__getitem__() takes no keyword arguments'
assert list.__setitem__(items, 0, 3) is None
assert list.__contains__(items, 3) is True
assert list.__eq__(items, [3, 2]) is True
assert list.__eq__(items, (3, 2)) is NotImplemented
assert list.__lt__(items, None) is NotImplemented
assert list.__lt__(items, [4]) is True
assert list.__le__(items, [3, 2]) is True
assert list.__gt__(items, [3]) is True
assert list.__ge__(items, [3, 2]) is True
assert list.__lt__([float('nan')], [0.0]) is False
assert list.__repr__(items) == '[3, 2]'
recursive = []
recursive.append(recursive)
assert recursive.__repr__() == '[[...]]'
assert list.__repr__(recursive) == repr(recursive)
assert list.__add__(items, [1]) == [3, 2, 1]
assert list.__mul__(items, 2) == [3, 2, 3, 2]
assert list.__rmul__(items, 2) == [3, 2, 3, 2]
assert list.__iadd__(items, (1,)) is items
assert list.__imul__(items, 2) is items
assert items == [3, 2, 1, 3, 2, 1]
assert list.__init__(items, items) is None
assert items == []

try:
    list.__add__(items, 1)
    assert False
except TypeError as exc:
    assert str(exc) == 'can only concatenate list (not "int") to list'

try:
    list.__imul__(items, 1.0)
    assert False
except TypeError as exc:
    assert str(exc) == "'float' object cannot be interpreted as an integer"

try:
    list.__new__(tuple)
    assert False
except TypeError as exc:
    assert str(exc) == 'list.__new__(tuple): tuple is not a subtype of list'

try:
    list.__setitem__(items, 0)
    assert False
except TypeError as exc:
    assert str(exc) == '__setitem__ expected 2 arguments, got 1'

try:
    items.__iadd__(other=[])
    assert False
except TypeError as exc:
    assert str(exc) == 'wrapper __iadd__() takes no keyword arguments'
assert items == []

try:
    list.__new__()
    assert False
except TypeError as exc:
    assert str(exc) == 'list.__new__(): not enough arguments'

try:
    list.__new__(42, [])
    assert False
except TypeError as exc:
    assert str(exc) == 'list.__new__(X): X is not a type object (int)'

items.append(1)
assert list.__init__(items) is None
assert items == []

try:
    items.__getitem__()
    assert False
except TypeError as exc:
    assert str(exc) == 'list.__getitem__() takes exactly one argument (0 given)'

try:
    list.__lt__([1], ['a'])
    assert False
except TypeError:
    pass
