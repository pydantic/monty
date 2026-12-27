import copy
import types
from collections import Counter, defaultdict


def raises(f, exc_type):
    try:
        f()
    except exc_type as e:
        return str(e)
    assert False, f'expected {exc_type.__name__}'


# === the type ===
class C:
    """doc"""

    x = 1

    def m(self):
        return 2


assert type(C.__dict__) is types.MappingProxyType
assert repr(types.MappingProxyType) == "<class 'mappingproxy'>"
assert types.MappingProxyType.__name__ == 'mappingproxy'
assert not isinstance(C.__dict__, dict)
assert repr(types.MappingProxyType[str, int]) == 'mappingproxy[str, int]'
assert 'MappingProxyType' in types.__all__
assert raises(lambda: type('S', (types.MappingProxyType,), {}), TypeError) == (
    "type 'mappingproxy' is not an acceptable base type"
)

# === cls.__dict__ is a new proxy over the live namespace on every read ===
p = C.__dict__
assert C.__dict__ is not C.__dict__
assert C.__dict__ == C.__dict__
assert p['x'] == 1
assert p['__doc__'] == 'doc'
assert p['m'](None) == 2
assert 'm' in p and '__init__' not in p
assert p.get('x') == 1 and p.get('missing') is None and p.get('missing', 7) == 7
C.y = 5
assert p['y'] == 5
assert 'y' in p
assert len(p) == len(C.__dict__)
assert raises(lambda: p['nope'], KeyError) == "'nope'"

# === a proxy over a dict reads it live ===
d = {'a': 1}
mp = types.MappingProxyType(d)
d['b'] = 2
assert dict(mp) == {'a': 1, 'b': 2}
assert list(mp) == ['a', 'b']
assert len(mp) == 2 and bool(mp) and not types.MappingProxyType({})
keys, values, items = mp.keys(), mp.values(), mp.items()
d['c'] = 3
assert list(keys) == ['a', 'b', 'c']
assert list(values) == [1, 2, 3]
assert list(items) == [('a', 1), ('b', 2), ('c', 3)]
assert type(keys).__name__ == 'dict_keys'
assert repr(mp) == "mappingproxy({'a': 1, 'b': 2, 'c': 3})"
assert list(reversed(mp)) == ['c', 'b', 'a']
assert mp == {'a': 1, 'b': 2, 'c': 3} and mp != {'a': 1}
assert raises(lambda: mp < mp, TypeError) == "'<' not supported between instances of 'mappingproxy' and 'mappingproxy'"


# a reflected `__eq__` sees a copy of the mapping, while `__ror__` gets the mapping itself
class Probe:
    def __eq__(self, other):
        probed['eq'] = other is d and type(other) is dict
        return NotImplemented

    def __ne__(self, other):
        probed['ne'] = other is d and type(other) is dict
        return NotImplemented

    def __ror__(self, other):
        probed['ror'] = other is d
        return NotImplemented

    __hash__ = None


probed = {}
assert (mp == Probe()) is False
assert (mp != Probe()) is True
raises(lambda: mp | Probe(), TypeError)
assert probed == {'eq': False, 'ne': False, 'ror': True}
assert types.MappingProxyType(Counter(a=1)) == Counter(a=1, b=0)

# === copies and unions give plain mappings ===
assert type(mp.copy()) is dict and mp.copy() == d and mp.copy() is not d
assert mp | {'z': 0} == {'a': 1, 'b': 2, 'c': 3, 'z': 0}
assert {'z': 0} | mp == {'z': 0, 'a': 1, 'b': 2, 'c': 3}
assert type(mp | {}) is dict
assert raises(lambda: mp | 1, TypeError) == "unsupported operand type(s) for |: 'dict' and 'int'"


def ior():
    q = mp
    q |= {'z': 0}


assert raises(ior, TypeError) == "'|=' is not supported by mappingproxy; use '|' instead"

# === the mapping's own type shows through ===
counted = types.MappingProxyType(Counter(a=2))
assert counted['missing'] == 0
assert type(counted.copy()) is Counter
assert repr(counted) == "mappingproxy(Counter({'a': 2}))"
assert repr(types.MappingProxyType(defaultdict(list))) == "mappingproxy(defaultdict(<class 'list'>, {}))"

# === writes are refused ===


def setitem():
    mp['a'] = 0


def delitem():
    del mp['a']


assert raises(setitem, TypeError) == "'mappingproxy' object does not support item assignment"
assert raises(delitem, TypeError) == "'mappingproxy' object does not support item deletion"
assert d['a'] == 1

# === hashing is the mapping's ===
assert raises(lambda: hash(mp), TypeError) == "unhashable type: 'dict'"
assert raises(lambda: {mp: 1}, TypeError) == "cannot use 'mappingproxy' as a dict key (unhashable type: 'dict')"
assert raises(lambda: {mp}, TypeError) == "cannot use 'mappingproxy' as a set element (unhashable type: 'dict')"
assert raises(lambda: hash(counted), TypeError) == "unhashable type: 'Counter'"
assert raises(lambda: {counted: 1}, TypeError) == (
    "cannot use 'mappingproxy' as a dict key (unhashable type: 'Counter')"
)
assert raises(lambda: hash(types.MappingProxyType(defaultdict(list))), TypeError) == (
    "unhashable type: 'collections.defaultdict'"
)
assert raises(lambda: hash(C.__dict__), TypeError) == "unhashable type: 'dict'"

# === proxies are accepted wherever a mapping is ===


def kwargs(**kw):
    return kw


assert dict(mp, z=0) == {'a': 1, 'b': 2, 'c': 3, 'z': 0}
assert {**mp} == d
assert kwargs(**mp) == d
target = {}
target.update(mp)
assert target == d
assert dict(C.__dict__)['x'] == 1

# === a namespace or dict holding its own proxy reprs it as `{...}` ===
C.me = C.__dict__
assert "'me': mappingproxy({...})" in repr(C.__dict__)
assert "'me': mappingproxy({...})" in repr(C.me)
looped = {}
looped['me'] = types.MappingProxyType(looped)
assert repr(looped['me']) == "mappingproxy({'me': mappingproxy({...})})"

# === the constructor ===
assert types.MappingProxyType(mapping={}) == {}
assert (
    raises(lambda: types.MappingProxyType(), TypeError) == "mappingproxy() missing required argument 'mapping' (pos 1)"
)
assert raises(lambda: types.MappingProxyType(1), TypeError) == 'mappingproxy() argument must be a mapping, not int'
assert raises(lambda: types.MappingProxyType((1,)), TypeError) == (
    'mappingproxy() argument must be a mapping, not tuple'
)
assert types.MappingProxyType(mp) == d

# === copying is refused, as pickling a proxy is ===
assert raises(lambda: copy.copy(mp), TypeError) == "cannot pickle 'mappingproxy' object"
assert raises(lambda: copy.deepcopy(mp), TypeError) == "cannot pickle 'mappingproxy' object"
