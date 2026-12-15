import copy
import csv
import io
import json
from collections import Counter, defaultdict

# === construction ===
fd = frozendict(a=1, b=2)
assert repr(fd) == "frozendict({'a': 1, 'b': 2})"
assert str(fd) == "frozendict({'a': 1, 'b': 2})"
assert repr(frozendict()) == 'frozendict()'
assert frozendict({'a': 1}) == {'a': 1}
assert frozendict([('a', 1), ('a', 2)]) == {'a': 2}
assert frozendict(zip('ab', [1, 2])) == {'a': 1, 'b': 2}
assert frozendict([[1, 2]]) == {1: 2}
assert frozendict(fd, c=3) == {'a': 1, 'b': 2, 'c': 3}
assert frozendict({'a': 1}, a=2) == {'a': 2}
assert repr(frozendict({1: frozendict(x=2)})) == "frozendict({1: frozendict({'x': 2})})"

# a generator source runs the suspendable path
assert frozendict((k, v) for k, v in [('a', 1), ('a', 2), ('b', 3)]) == {'a': 2, 'b': 3}
assert frozendict((p for p in [('a', 1)]), a=2, c=3) == {'a': 2, 'c': 3}
assert type(frozendict(p for p in [])) is frozendict
try:
    frozendict(p for p in [('a', 1), 'abc'])
    assert False, 'expected ValueError'
except ValueError as e:
    assert str(e) == 'dictionary update sequence element #1 has length 3; 2 is required'

# an exact frozendict passed alone is returned unchanged
assert frozendict(fd) is fd
assert frozendict(**fd) is not fd
assert frozendict() is not frozendict()
assert fd.copy() is fd

# === type ===
assert type(fd) is frozendict
assert type(fd).__name__ == 'frozendict'
assert isinstance(fd, frozendict)
assert not isinstance(fd, dict), 'frozendict is not a dict subclass'
assert not isinstance({}, frozendict), 'dict is not a frozendict'
assert repr(frozendict[int, str]) == 'frozendict[int, str]'

# === read access ===
assert fd['a'] == 1
assert fd.get('a') == 1
assert fd.get('z') is None
assert fd.get('z', 5) == 5
assert len(fd) == 2
assert 'a' in fd
assert 'z' not in fd
assert list(fd) == ['a', 'b']
assert list(reversed(fd)) == ['b', 'a']
assert sorted(frozendict(b=1, a=2).items()) == [('a', 2), ('b', 1)]
assert bool(fd)
assert not frozendict()

# === views ===
assert repr(fd.keys()) == "dict_keys(['a', 'b'])"
assert repr(fd.values()) == 'dict_values([1, 2])'
assert repr(fd.items()) == "dict_items([('a', 1), ('b', 2)])"
assert fd.keys() == {'a', 'b'}
assert fd.keys() | {'q'} == {'a', 'b', 'q'}
assert fd.items() & {('a', 1)} == {('a', 1)}

# === equality ===
assert fd == {'a': 1, 'b': 2}
assert {'a': 1, 'b': 2} == fd
assert fd == frozendict(b=2, a=1)
assert frozendict(a=1) == frozendict(a=1.0)
assert frozendict(a=1) != {'a': 2}
assert Counter(b=1) == frozendict(b=1)

# === hashing ===
assert hash(fd) == hash(frozendict(b=2, a=1))
assert hash(frozendict(a=1)) == hash(frozenset({('a', 1)}))
assert hash(frozendict()) == hash(frozenset())
keyed = {fd: 'x'}
assert keyed[frozendict(b=2, a=1)] == 'x'
assert frozendict(a=1) in {frozendict(a=1), frozendict(b=2)}
assert {frozendict(a=frozendict(b=1)): 1}[frozendict(a=frozendict(b=1))] == 1

try:
    hash(frozendict(a=[]))
    assert False, 'expected TypeError'
except TypeError as e:
    assert str(e) == "unhashable type: 'list'"

try:
    hash(frozendict(a=frozendict(b={})))
    assert False, 'expected TypeError'
except TypeError as e:
    assert str(e) == "unhashable type: 'dict'"

try:
    {frozendict(a=[]): 1}
    assert False, 'expected TypeError'
except TypeError as e:
    assert str(e) == "cannot use 'frozendict' as a dict key (unhashable type: 'list')"

try:
    {frozendict(a=[])}
    assert False, 'expected TypeError'
except TypeError as e:
    assert str(e) == "cannot use 'frozendict' as a set element (unhashable type: 'list')"

# an unhashable key of a frozendict names the frozendict
for make in [
    lambda: fd[[1]],
    lambda: [1] in fd,
    lambda: fd.get([1]),
    lambda: frozendict.fromkeys([[1]]),
    lambda: frozendict([([1], 2)]),
    lambda: frozendict(pair for pair in [([1], 2)]),
]:
    try:
        make()
        assert False, 'expected TypeError'
    except TypeError as e:
        assert str(e) == "cannot use 'list' as a frozendict key (unhashable type: 'list')"

try:
    fd | {(1, [2]): 3}
    assert False, 'expected TypeError'
except TypeError as e:
    assert str(e) == "cannot use 'tuple' as a dict key (unhashable type: 'list')"

# === union ===
merged = fd | {'c': 3}
assert merged == {'a': 1, 'b': 2, 'c': 3}
assert type(merged) is frozendict
assert type({'c': 3} | fd) is dict
assert {'c': 3} | fd == {'c': 3, 'a': 1, 'b': 2}
assert type(fd | fd) is frozendict
assert frozendict(a=1) | frozendict(a=2) == {'a': 2}
assert type(fd | Counter(a=1)) is frozendict
assert type(Counter(a=1) | fd) is dict
assert type(fd | defaultdict(int, a=1)) is frozendict
assert type(defaultdict(int, a=1) | fd) is defaultdict

# `|=` rebinds the name to a new frozendict
alias = fd
alias |= {'z': 9}
assert alias == {'a': 1, 'b': 2, 'z': 9}
assert type(alias) is frozendict
assert fd == {'a': 1, 'b': 2}

try:
    fd | 1
    assert False, 'expected TypeError'
except TypeError as e:
    assert str(e) == "unsupported operand type(s) for |: 'frozendict' and 'int'"

# === dicts built from a frozendict ===
d = {'x': 0}
d.update(fd)
assert d == {'x': 0, 'a': 1, 'b': 2}
d2 = dict(x=1)
d2 |= fd
assert d2 == {'x': 1, 'a': 1, 'b': 2}
assert dict(fd) == {'a': 1, 'b': 2}
assert type(dict(fd)) is dict
assert {**fd} == {'a': 1, 'b': 2}
assert Counter(frozendict(a=2)) == Counter(a=2)
assert defaultdict(int, frozendict(a=1)) == {'a': 1}
assert dict.fromkeys(fd) == {'a': None, 'b': None}


def kwargs(**kw):
    return kw


assert kwargs(**fd) == {'a': 1, 'b': 2}
assert '%(a)s' % fd == '1'
assert '{a}'.format_map(fd) == '1'
assert str.maketrans(frozendict(a='b')) == {97: 'b'}
assert json.dumps(fd) == '{"a": 1, "b": 2}'
assert json.dumps([fd, {'n': frozendict()}]) == '[{"a": 1, "b": 2}, {"n": {}}]'
counter = Counter(a=1)
counter.update(frozendict(a=2))
assert counter == {'a': 3}
assert type('FromFrozen', (), frozendict(x=1)).x == 1
rows = io.StringIO()
csv.DictWriter(rows, ['a', 'b']).writerow(fd)
assert rows.getvalue() == '1,2\r\n'

# === fromkeys ===
fk = frozendict.fromkeys('ab', 0)
assert fk == {'a': 0, 'b': 0}
assert type(fk) is frozendict
assert frozendict.fromkeys(range(2)) == {0: None, 1: None}

# === __getnewargs__ ===
newargs = frozendict(a=1).__getnewargs__()
assert newargs == ({'a': 1},)
assert type(newargs[0]) is dict

# === immutability ===
try:
    fd['x'] = 1
    assert False, 'expected TypeError'
except TypeError as e:
    assert str(e) == "'frozendict' object does not support item assignment"

try:
    del fd['a']
    assert False, 'expected TypeError'
except TypeError as e:
    assert str(e) == "'frozendict' object does not support item deletion"

try:
    fd['a'] += 1
    assert False, 'expected TypeError'
except TypeError as e:
    assert str(e) == "'frozendict' object does not support item assignment"

for name in ['update', 'pop', 'popitem', 'clear', 'setdefault']:
    try:
        getattr(fd, name)
        assert False, 'expected AttributeError'
    except AttributeError as e:
        assert str(e) == f"'frozendict' object has no attribute '{name}'"

try:
    dict.update(frozendict(), {})
    assert False, 'expected TypeError'
except TypeError as e:
    assert str(e) == "descriptor 'update' for 'dict' objects doesn't apply to a 'frozendict' object"

try:
    frozendict.get({'a': 1}, 'a')
    assert False, 'expected TypeError'
except TypeError as e:
    assert str(e) == "descriptor 'get' for 'frozendict' objects doesn't apply to a 'dict' object"

assert fd == {'a': 1, 'b': 2}

# === argument errors ===
try:
    frozendict({}, {})
    assert False, 'expected TypeError'
except TypeError as e:
    assert str(e) == 'frozendict expected at most 1 argument, got 2'

try:
    frozendict(1)
    assert False, 'expected TypeError'
except TypeError as e:
    assert str(e) == "'int' object is not iterable"

try:
    frozendict([(1, 2, 3)])
    assert False, 'expected ValueError'
except ValueError as e:
    assert str(e) == 'dictionary update sequence element #0 has length 3; 2 is required'

try:
    frozendict(a=1)['b']
    assert False, 'expected KeyError'
except KeyError as e:
    assert e.args == ('b',)

try:
    fd.get()
    assert False, 'expected TypeError'
except TypeError as e:
    assert str(e) == 'get expected at least 1 argument, got 0'

try:
    fd.keys(1)
    assert False, 'expected TypeError'
except TypeError as e:
    assert str(e) == 'frozendict.keys() takes no arguments (1 given)'

try:
    fd.copy(1)
    assert False, 'expected TypeError'
except TypeError as e:
    assert str(e) == 'frozendict.copy() takes no arguments (1 given)'

try:
    frozendict.fromkeys()
    assert False, 'expected TypeError'
except TypeError as e:
    assert str(e) == 'fromkeys expected at least 1 argument, got 0'

try:
    fd < fd
    assert False, 'expected TypeError'
except TypeError as e:
    assert str(e) == "'<' not supported between instances of 'frozendict' and 'frozendict'"

# === copy ===
assert copy.copy(fd) is fd
deep = copy.deepcopy(fd)
assert deep == fd
assert deep is not fd
assert type(deep) is frozendict
assert hash(deep) == hash(fd)
inner = [1]
deep_inner = copy.deepcopy(frozendict(a=inner))
assert deep_inner['a'] == [1]
assert deep_inner['a'] is not inner

# a cycle through a list
cycle_list = []
cyclic = frozendict(a=cycle_list)
cycle_list.append(cyclic)
assert repr(cyclic) == "frozendict({'a': [frozendict({...})]})"
cyclic_copy = copy.deepcopy(cyclic)
assert cyclic_copy['a'][0] is cyclic_copy


# a cycle that hashes the copy: it is only reachable once complete
class Holder:
    pass


holder = Holder()
hashed = frozendict(h=holder, k=1)
holder.members = {hashed}
holder.keyed = {hashed: 'v'}
hashed_copy = copy.deepcopy(hashed)
assert hashed_copy in hashed_copy['h'].members
assert hashed_copy['h'].keyed[hashed_copy] == 'v'

# `__deepcopy__` never sees a partially filled frozendict in the memo
seen = []


class Peek:
    def __deepcopy__(self, memo):
        seen.extend(v for v in memo.values() if type(v) is frozendict)
        return 1


assert copy.deepcopy(frozendict(a=Peek(), b=2)) == {'a': 1, 'b': 2}
assert seen == []

# === match ===
match fd:
    case {'a': x}:
        matched = x
    case _:
        matched = None
assert matched == 1

match fd:
    case frozendict(whole):
        matched = whole
    case _:
        matched = None
assert matched is fd

match {'a': 1}:
    case frozendict():
        matched = 'frozendict'
    case dict():
        matched = 'dict'
assert matched == 'dict'

# === frozendict namespaces for annotation evaluation ===
from annotationlib import ForwardRef

assert ForwardRef('int').evaluate(locals=frozendict(int=int)) is int
assert ForwardRef('int').evaluate(globals=frozendict(int=int)) is int
namespace = frozendict(a=1)
try:
    ForwardRef('(z := 5)').evaluate(locals=namespace)
    assert False, 'expected TypeError'
except TypeError as e:
    assert str(e) == "'frozendict' object does not support item assignment"
assert namespace == {'a': 1}

# === unbound Counter methods ===
counts = frozendict(a=1, b=3)
assert Counter.most_common(counts) == [('b', 3), ('a', 1)]
assert list(Counter.elements(counts)) == ['a', 'b', 'b', 'b']
assert Counter.total(counts) == 4
assert Counter.update(counts, '') is None
assert Counter.update(counts, frozendict()) is None
try:
    Counter.update(frozendict(), {})
    assert False, 'expected TypeError'
except TypeError as e:
    assert str(e) == 'super(type, obj): obj (instance of frozendict) is not an instance or subtype of type (Counter).'
try:
    Counter.update({}, frozendict(a=1))
    assert False, 'expected TypeError'
except TypeError as e:
    assert str(e) == 'super(type, obj): obj (instance of dict) is not an instance or subtype of type (Counter).'
assert Counter.subtract(counts, {}) is None
for method, source in [(Counter.update, 'a'), (Counter.update, {'a': 1}), (Counter.subtract, 'a')]:
    try:
        method(counts, source)
        assert False, 'expected TypeError'
    except TypeError as e:
        assert str(e) == "'frozendict' object does not support item assignment"


def first_then_fail():
    yield 'a'
    raise ValueError('not reached')


# the first element ends the call, before the rest of the iterable is read
for method in (Counter.update, Counter.subtract):
    for source in (first_then_fail(), iter(int, 1)):
        try:
            method(counts, source)
            assert False, 'expected TypeError'
        except TypeError as e:
            assert str(e) == "'frozendict' object does not support item assignment"
    try:
        method(counts, iter([[1], 'a']))
        assert False, 'expected TypeError'
    except TypeError as e:
        assert str(e) == "cannot use 'list' as a frozendict key (unhashable type: 'list')"
try:
    Counter.update(counts, a=1)
    assert False, 'expected AttributeError'
except AttributeError as e:
    assert str(e) == "'frozendict' object has no attribute 'update'"
try:
    Counter.subtract(counts, [], a=1)
    assert False, 'expected AttributeError'
except AttributeError as e:
    assert str(e) == "'frozendict' object has no attribute 'subtract'"
assert counts == {'a': 1, 'b': 3}

# === class __annotations__ ===
import typing


class Annotated:
    pass


Annotated.__annotations__ = frozendict(a=int)
try:
    typing.get_type_hints(Annotated)
    assert False, 'expected ValueError'
except ValueError as e:
    assert str(e).endswith("Annotated'>.__annotations__ is neither a dict nor None")
