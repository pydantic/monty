from collections import Counter, deque, defaultdict, namedtuple

Point = namedtuple('Point', 'x y')

# === which native containers define which special methods ===
SPECIAL = [
    '__len__',
    '__getitem__',
    '__setitem__',
    '__delitem__',
    '__contains__',
    '__hash__',
    '__eq__',
    '__ne__',
    '__add__',
    '__mul__',
    '__rmul__',
    '__mod__',
    '__iadd__',
    '__imul__',
    '__repr__',
]


def present(value):
    return [name for name in SPECIAL if getattr(value, name, None) is not None]


assert present((1, 2)) == [
    '__len__',
    '__getitem__',
    '__contains__',
    '__hash__',
    '__eq__',
    '__ne__',
    '__add__',
    '__mul__',
    '__rmul__',
    '__repr__',
]
assert present(b'ab') == [
    '__len__',
    '__getitem__',
    '__contains__',
    '__hash__',
    '__eq__',
    '__ne__',
    '__add__',
    '__mul__',
    '__rmul__',
    '__mod__',
    '__repr__',
]
assert present({1: 2}) == [
    '__len__',
    '__getitem__',
    '__setitem__',
    '__delitem__',
    '__contains__',
    '__eq__',
    '__ne__',
    '__repr__',
]
assert present({1}) == ['__len__', '__contains__', '__eq__', '__ne__', '__repr__']
assert present(frozenset({1})) == ['__len__', '__contains__', '__hash__', '__eq__', '__ne__', '__repr__']
assert present(range(3)) == ['__len__', '__getitem__', '__contains__', '__hash__', '__eq__', '__ne__', '__repr__']
assert present(deque([1])) == [
    '__len__',
    '__getitem__',
    '__setitem__',
    '__delitem__',
    '__contains__',
    '__eq__',
    '__ne__',
    '__add__',
    '__mul__',
    '__rmul__',
    '__iadd__',
    '__imul__',
    '__repr__',
]
assert present(Point(1, 2)) == present((1, 2))
assert present([1]) == [
    '__len__',
    '__getitem__',
    '__setitem__',
    '__delitem__',
    '__contains__',
    '__eq__',
    '__ne__',
    '__add__',
    '__mul__',
    '__rmul__',
    '__iadd__',
    '__imul__',
    '__repr__',
]
assert present('a') == [
    '__len__',
    '__getitem__',
    '__contains__',
    '__hash__',
    '__eq__',
    '__ne__',
    '__add__',
    '__mul__',
    '__rmul__',
    '__mod__',
    '__repr__',
]
assert present({1: 2}.keys()) == ['__len__', '__contains__', '__eq__', '__ne__', '__repr__']
assert present({1: 2}.items()) == ['__len__', '__contains__', '__eq__', '__ne__', '__repr__']
# CPython also inherits `__eq__`, `__ne__` and `__hash__` from `object` here
assert {'__len__', '__repr__'} <= set(present({1: 2}.values()))
assert getattr({1: 2}.values(), '__contains__', None) is None

ORDERING = ['__lt__', '__le__', '__gt__', '__ge__']
for value in [(1,), Point(1, 2), b'a', [1], 'a', {1}, frozenset(), deque()]:
    assert [name for name in ORDERING if getattr(value, name, None) is None] == []

# === tuple and named tuples ===
pair = (1, 2)
assert tuple.__len__(pair) == 2
assert pair.__getitem__(-1) == 2
assert pair.__getitem__(slice(0, 1)) == (1,)
assert tuple.__contains__(pair, 2) is True
assert pair.__hash__() == hash(pair)
assert pair.__eq__((1, 2)) is True
assert pair.__eq__([1, 2]) is NotImplemented
assert pair.__ne__((1, 2)) is False
assert pair.__ne__(1) is NotImplemented
assert pair.__lt__((1, 3)) is True
assert pair.__le__((1, 2)) is True
assert pair.__gt__((1,)) is True
assert pair.__ge__((2,)) is False
assert pair.__lt__([1]) is NotImplemented
assert pair.__add__((3,)) == (1, 2, 3)
assert pair.__mul__(2) == (1, 2, 1, 2)
assert pair.__rmul__(2) == (1, 2, 1, 2)
assert pair.__repr__() == '(1, 2)'
point = Point(1, 2)
assert point.__len__() == 2
assert point.__getitem__(1) == 2
assert point.__contains__(1) is True
assert point.__hash__() == hash((1, 2))
assert point.__eq__((1, 2)) is True
assert point.__mul__(2) == (1, 2, 1, 2)
assert point.__repr__() == 'Point(x=1, y=2)'
assert point.__lt__((1, 3)) is True
assert pair.__ge__(Point(1, 2)) is True
assert point.__lt__([1]) is NotImplemented
assert point.__add__((3,)) == (1, 2, 3)
assert (0,).__add__(point) == (0, 1, 2)

# unbound tuple methods accept a named tuple
assert tuple.__len__(point) == 2
assert tuple.__getitem__(point, 0) == 1
assert tuple.__eq__(point, (1, 2)) is True
# a named tuple on the right is still a tuple
assert tuple.__eq__((1, 2), point) is True
assert (1, 2).__ne__(point) is False
assert (1, 3).__eq__(point) is False
assert (1, 2) == point
assert tuple.__lt__(point, (3,)) is True
assert tuple.__add__(point, (3,)) == (1, 2, 3)
assert tuple.__hash__(point) == hash((1, 2))
assert tuple.__repr__(point) == '(1, 2)'
assert tuple.__repr__(Point((1,), 2)) == '((1,), 2)'
assert tuple.__repr__(namedtuple('One', 'x')(1)) == '(1,)'

# an unhashable item is named, not the tuple holding it
for value in [([],), Point([], 1)]:
    try:
        value.__hash__()
        assert False, 'expected TypeError'
    except TypeError as exc:
        assert str(exc) == "unhashable type: 'list'"

try:
    pair.__add__([1])
    assert False, 'expected TypeError'
except TypeError as exc:
    assert str(exc) == 'can only concatenate tuple (not "list") to tuple'

try:
    pair + [1]
    assert False, 'expected TypeError'
except TypeError as exc:
    assert str(exc) == 'can only concatenate tuple (not "list") to tuple'

try:
    point + [1]
    assert False, 'expected TypeError'
except TypeError as exc:
    assert str(exc) == 'can only concatenate tuple (not "list") to tuple'

try:
    pair.__mul__('x')
    assert False, 'expected TypeError'
except TypeError as exc:
    assert str(exc) == "'str' object cannot be interpreted as an integer"

try:
    point.__add__([1])
    assert False, 'expected TypeError'
except TypeError as exc:
    assert str(exc) == 'can only concatenate tuple (not "list") to tuple'

try:
    pair.__len__(1)
    assert False, 'expected TypeError'
except TypeError as exc:
    assert str(exc) == 'expected 0 arguments, got 1'

try:
    tuple.__repr__(point, 1)
    assert False, 'expected TypeError'
except TypeError as exc:
    assert str(exc) == 'expected 0 arguments, got 1'

# === bytes ===
data = b'ab'
assert bytes.__len__(data) == 2
assert data.__getitem__(0) == 97
assert data.__contains__(97) is True
assert data.__contains__(b'b') is True
assert data.__hash__() == hash(data)
assert data.__eq__(b'ab') is True
assert data.__ne__(b'ab') is False
assert data.__lt__(b'b') is True
assert data.__ge__(b'ab') is True
assert data.__lt__('b') is NotImplemented
assert data.__add__(b'c') == b'abc'
assert data.__mul__(2) == b'abab'
assert b'%d'.__mod__(3) == b'3'
assert data.__repr__() == "b'ab'"

try:
    data.__add__('x')
    assert False, 'expected TypeError'
except TypeError as exc:
    assert str(exc) == "can't concat str to bytes"

try:
    data + 'x'
    assert False, 'expected TypeError'
except TypeError as exc:
    assert str(exc) == "can't concat str to bytes"

# === dict ===
mapping = {1: 2}
assert dict.__len__(mapping) == 1
assert mapping.__getitem__(1) == 2
assert dict.__setitem__(mapping, 3, 4) is None
assert mapping == {1: 2, 3: 4}
assert mapping.__delitem__(3) is None
assert mapping == {1: 2}
assert mapping.__contains__(1) is True
assert dict.__contains__(mapping, 2) is False
assert mapping.__eq__({1: 2}) is True
assert mapping.__eq__(1) is NotImplemented
assert mapping.__ne__({}) is True
assert mapping.__repr__() == '{1: 2}'

try:
    mapping.__getitem__(9)
    assert False, 'expected KeyError'
except KeyError:
    pass

try:
    mapping.__delitem__(9)
    assert False, 'expected KeyError'
except KeyError:
    pass

try:
    mapping.__contains__([])
    assert False, 'expected TypeError'
except TypeError as exc:
    assert str(exc) == "cannot use 'list' as a dict key (unhashable type: 'list')"

try:
    mapping.__getitem__()
    assert False, 'expected TypeError'
except TypeError as exc:
    assert str(exc) == 'dict.__getitem__() takes exactly one argument (0 given)'

# unbound dict methods ignore the subclass, but call its `__missing__`
assert defaultdict(list).__getitem__('k') == []
assert dict.__getitem__(defaultdict(int), 'k') == 0
assert Counter().__getitem__('z') == 0
assert dict.__repr__(defaultdict(int)) == '{}'
assert dict.__repr__(Counter('a')) == "{'a': 1}"
assert defaultdict(int).__repr__() == "defaultdict(<class 'int'>, {})"
assert Counter('ab').__repr__() == "Counter({'a': 1, 'b': 1})"
assert dict.__eq__(Counter(a=0), Counter()) is False
assert Counter(a=0).__eq__(Counter()) is True
assert Counter(a=1).__eq__({'a': 1}) is NotImplemented
assert Counter(a=1).__ne__(Counter(a=2)) is True
cyclic = {}
cyclic[1] = cyclic
assert dict.__repr__(cyclic) == '{1: {...}}'

try:
    mapping.__eq__()
    assert False, 'expected TypeError'
except TypeError as exc:
    assert str(exc) == 'expected 1 argument, got 0'

# === list and str ===
values = [1, 2, 3]
assert values.__ne__([1, 2, 3]) is False
assert values.__ne__(1) is NotImplemented
assert values.__delitem__(0) is None
assert values.__delitem__(slice(0, 1)) is None
assert values == [3]
assert 'a'.__ne__('a') is False
assert 'a'.__ne__(1) is NotImplemented

# === set and frozenset ===
items = {1}
frozen = frozenset({1})
assert set.__len__(items) == 1
assert items.__contains__(1) is True
assert {frozenset({1})}.__contains__({1}) is True
assert frozenset.__contains__(frozen, 2) is False
assert items.__eq__(frozen) is True
assert items.__ne__({2}) is True
assert items.__lt__({1, 2}) is True
assert items.__le__(frozen) is True
assert items.__gt__(set()) is True
assert items.__ge__({1, 2}) is False
assert items.__lt__(1) is NotImplemented
# the operators also compare with dict views, but the methods do not
assert items.__lt__({1: 2, 3: 4}.keys()) is NotImplemented
assert frozen.__lt__({1: 2, 3: 4}.keys()) is NotImplemented
assert items < {1: 2, 3: 4}.keys()
assert frozen.__hash__() == hash(frozen)
assert items.__repr__() == '{1}'
assert frozen.__repr__() == 'frozenset({1})'

# === range ===
numbers = range(5)
assert range.__len__(numbers) == 5
assert numbers.__getitem__(-1) == 4
assert numbers.__getitem__(slice(1, 3)) == range(1, 3)
assert numbers.__contains__(4) is True
assert numbers.__hash__() == hash(numbers)
assert numbers.__eq__(range(0, 5)) is True
assert numbers.__ne__(range(5)) is False
assert numbers.__repr__() == 'range(0, 5)'

# === deque ===
queue = deque([1, 2])
assert deque.__len__(queue) == 2
assert queue.__getitem__(0) == 1
assert queue.__setitem__(0, 9) is None
assert queue.__delitem__(0) is None
assert queue == deque([2])
assert queue.__contains__(2) is True
assert queue.__eq__(deque([2])) is True
assert queue.__ne__(deque([2])) is False
assert queue.__lt__(deque([3])) is True
assert queue.__ge__(deque([2])) is True
assert queue.__lt__([3]) is NotImplemented
assert queue.__add__(deque([3])) == deque([2, 3])
assert queue.__mul__(2) == deque([2, 2])
assert queue.__iadd__([7]) is queue
assert queue.__imul__(2) is queue
assert queue == deque([2, 7, 2, 7])
assert queue.__repr__() == 'deque([2, 7, 2, 7])'

for call, message in [
    (lambda: queue.__getitem__(slice(0, 1)), "'slice' object cannot be interpreted as an integer"),
    (lambda: queue.__setitem__('a', 1), "'str' object cannot be interpreted as an integer"),
    (lambda: queue.__delitem__('x'), "'str' object cannot be interpreted as an integer"),
    (lambda: queue.__setitem__(0), '__setitem__ expected 2 arguments, got 1'),
]:
    try:
        call()
        assert False, 'expected TypeError'
    except TypeError as exc:
        assert str(exc) == message

try:
    queue.__add__([3])
    assert False, 'expected TypeError'
except TypeError as exc:
    assert str(exc) == 'can only concatenate deque (not "list") to deque'

# === dict views ===
keys = {1: 2}.keys()
pairs = {1: 2}.items()
values = {1: 2}.values()
assert keys.__len__() == 1
assert keys.__contains__(1) is True
assert keys.__eq__({1}) is True
assert keys.__ne__({1}) is False
assert keys.__repr__() == 'dict_keys([1])'
assert pairs.__contains__((1, 2)) is True
assert pairs.__repr__() == 'dict_items([(1, 2)])'
assert values.__len__() == 1
assert values.__repr__() == 'dict_values([2])'

# === int.__index__ ===
assert (5).__index__() == 5
assert int.__index__(7) == 7
assert (2**70).__index__() == 2**70
assert True.__index__() == 1
assert int.__index__(False) == 0
assert type(True.__index__()) is int

# === deque index too large ===
big = 2**35 * 2**35
for call in [lambda: queue.__getitem__(big), lambda: queue.__setitem__(big, 1), lambda: queue.__delitem__(big)]:
    try:
        call()
        assert False, 'expected OverflowError'
    except OverflowError as exc:
        assert str(exc) == "cannot fit 'int' into an index-sized integer"
