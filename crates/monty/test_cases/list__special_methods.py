items = []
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

result = []


class Element:
    def __lt__(self, other):
        return result


class Reflected:
    def __gt__(self, other):
        return result


assert list.__lt__([Element()], [None]) is result
assert list.__lt__(items, Reflected()) is NotImplemented
assert (items < Reflected()) is result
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
