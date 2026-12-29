# === Construction ===
s = set()
assert len(s) == 0
assert s == set()

s = set([1, 2, 3])
assert len(s) == 3

# === Basic Methods ===
s = set()
s.add(1)
s.add(2)
s.add(1)  # duplicate
assert len(s) == 2

# === Discard and Remove ===
s = set([1, 2, 3])
s.discard(2)
assert len(s) == 2
s.discard(99)  # should not raise
assert len(s) == 2

# === Pop ===
s = set([1])
v = s.pop()
assert v == 1
assert len(s) == 0

# === Clear ===
s = set([1, 2, 3])
s.clear()
assert len(s) == 0

# === Copy ===
s = set([1, 2, 3])
s2 = s.copy()
assert s == s2
s.add(4)
assert s != s2

# === Update ===
s = set([1, 2])
s.update([2, 3, 4])
assert len(s) == 4
s.update([5], (6,), {7})
assert s == {1, 2, 3, 4, 5, 6, 7}
s.update()
assert s == {1, 2, 3, 4, 5, 6, 7}

# each argument is applied before the next is read
s = {1}
try:
    s.update([2], 3, [4])
    assert False, 'expected TypeError'
except TypeError as exc:
    assert str(exc) == "'int' object is not iterable"
assert s == {1, 2}

try:
    s.update(x=[3])
    assert False, 'expected TypeError'
except TypeError as exc:
    assert str(exc) == 'set.update() takes no keyword arguments'

# === Union ===
s1 = set([1, 2])
s2 = set([2, 3])
u = s1.union(s2)
assert len(u) == 3
assert s1.union([3], (4,), {5}) == {1, 2, 3, 4, 5}
assert s1.union() == s1
assert s1.union() is not s1

# === Intersection ===
s1 = set([1, 2, 3])
s2 = set([2, 3, 4])
i = s1.intersection(s2)
assert len(i) == 2
assert s1.intersection([3, 2], {2, 4}) == {2}
assert s1.intersection() == s1
assert s1.intersection() is not s1

# Stop once all members have matched. The next argument may be the very same iterator.
shared = iter([1, 2, 2, 3])
assert {1, 2}.intersection(shared, shared) == {2}

# The matching object comes from the iterable, even when it compares equal to a member.
assert next(iter({1}.intersection([True, 2]))) is True
empty_it = iter([1, 2])
assert set().intersection(empty_it) == set()
assert list(empty_it) == []

# === Difference ===
s1 = set([1, 2, 3])
s2 = set([2, 3, 4])
d = s1.difference(s2)
assert len(d) == 1
assert {1, 2, 3, 4}.difference({1}, [2], (3,)) == {4}
assert s1.difference() == s1
assert s1.difference() is not s1

# === Union, intersection and difference arguments ===
for call in [
    lambda: {1}.union([2], 3, [4]),
    lambda: {1}.intersection([1], 3, [4]),
    lambda: {1}.difference([2], 3, [4]),
]:
    try:
        call()
        assert False, 'expected TypeError'
    except TypeError as exc:
        assert str(exc) == "'int' object is not iterable"

try:
    {1}.union(x=[2])
    assert False, 'expected TypeError'
except TypeError as exc:
    assert str(exc) == 'set.union() takes no keyword arguments'

# === Symmetric Difference ===
s1 = set([1, 2, 3])
s2 = set([2, 3, 4])
sd = s1.symmetric_difference(s2)
assert len(sd) == 2

# === Binary operators ===
s = {1, 2}
t = {2, 3}
fs = frozenset([2, 3])

assert s & t == {2}
assert s | t == {1, 2, 3}
assert s ^ t == {1, 3}
assert s - t == {1}

assert s & fs == {2}
assert s | fs == {1, 2, 3}
assert s ^ fs == {1, 3}
assert s - fs == {1}

keys = {'a': 1, 'b': 2}.keys()
items = {'a': 1, 'b': 2}.items()
assert {'a'} & keys == {'a'}
assert {'a'} | keys == {'a', 'b'}
assert {('a', 1)} ^ items == {('b', 2)}
assert {('a', 1), ('b', 2)} - items == set()

assert type(s & fs).__name__ == 'set'

try:
    s & [1, 2]
    assert False, 'set operators reject non-set rhs'
except TypeError as e:
    assert str(e) == "unsupported operand type(s) for &: 'set' and 'list'"

try:
    s | [1, 2]
    assert False, 'set union operator rejects non-set rhs'
except TypeError as e:
    assert str(e) == "unsupported operand type(s) for |: 'set' and 'list'"

try:
    s ^ [1, 2]
    assert False, 'set xor operator rejects non-set rhs'
except TypeError as e:
    assert str(e) == "unsupported operand type(s) for ^: 'set' and 'list'"

try:
    s - [1, 2]
    assert False, 'set subtraction operator rejects non-set rhs'
except TypeError as e:
    assert str(e) == "unsupported operand type(s) for -: 'set' and 'list'"

# === Issubset ===
s1 = set([1, 2])
s2 = set([1, 2, 3])
assert s1.issubset(s2) == True
assert s2.issubset(s1) == False
# non-Ref iterable argument (range) must not raise
assert set([1, 2, 3]).issubset(range(10)) == True

# === Issuperset ===
s1 = set([1, 2, 3])
s2 = set([1, 2])
assert s1.issuperset(s2) == True
assert s2.issuperset(s1) == False
assert set([1, 2, 3]).issuperset(range(1, 3)) == True

# === Isdisjoint ===
s1 = set([1, 2])
s2 = set([3, 4])
s3 = set([2, 3])
assert s1.isdisjoint(s2) == True
assert s1.isdisjoint(s3) == False
assert set([1, 2, 3]).isdisjoint(range(10, 20)) == True

# === Bool ===
assert bool(set()) == False
assert bool(set([1])) == True

# === repr ===
assert repr(set()) == 'set()'
# non-empty set repr has no type prefix; frozenset repr does
assert repr({1, 2}) == '{1, 2}' or repr({1, 2}) == '{2, 1}', 'set repr should not have a type prefix'
assert repr(frozenset()) == 'frozenset()'
fs_repr = repr(frozenset({1, 2}))
assert fs_repr == 'frozenset({1, 2})' or fs_repr == 'frozenset({2, 1})', 'frozenset repr should include the type name'

# === Construction with nested heap objects ===
# The temporary list argument is dropped after construction; a missed refcount
# increment on the nested tuple would corrupt these.
assert repr(set([(1, 2)])) == '{(1, 2)}'
assert repr(set([(3, 4)])) == '{(3, 4)}'
assert repr(frozenset([(5, 6)])) == 'frozenset({(5, 6)})'

# === Set literals ===
s = {1, 2, 3}
assert len(s) == 3

s = {1, 1, 2, 2, 3}
assert len(s) == 3

# Set literal with expressions
x = 5
s = {x, x + 1, x + 2}
assert len(s) == 3

# === Set unpacking (PEP 448) ===
a = [1, 2]
b = [3, 4]
assert {*a} == {1, 2}
assert {*a, *b} == {1, 2, 3, 4}
assert {0, *a, 5} == {0, 1, 2, 5}
assert {*[]} == set()
assert {*(1, 2)} == {1, 2}
assert {*{'a': 1, 'b': 2}} == {'a', 'b'}
assert {*'aab'} == {'a', 'b'}
# Heap-allocated set: covers the HeapData::Set arm in set_extend
inner_set = {1, 2, 3}
assert {*inner_set} == {1, 2, 3}
# Heap-allocated Str (result of concat, not interned): covers HeapData::Str in set_extend
hs = 'hel' + 'lo'
assert {*hs} == {'h', 'e', 'l', 'o'}


# Non-iterable heap-allocated Ref (closure) hits the inner `_` arm in set_extend.
# A plain top-level function is Value::DefFunction (not a Ref), so a closure is
# required to reach the Value::Ref(_) branch (HeapData that is not List/Tuple/Set/Dict/Str).
def _make_set_unpack_closure():
    _sentinel = 1

    def _inner():
        return _sentinel

    return _inner


_set_unpack_closure = _make_set_unpack_closure()
try:
    _x = {*_set_unpack_closure}
    assert False, 'expected TypeError for non-iterable heap closure in set unpack'
except TypeError:
    pass

# === `in` / `not in` ===
members = {1, 2, 3}
assert 2 in members
assert 9 not in members


# === an asymmetric __eq__ is always asked stored-value-first ===
# CPython's set lookup compares the stored element on the left, so a stored
# element claiming equality wins regardless of what the incoming one says.
class Asym:
    def __init__(self, result):
        self.result = result

    def __hash__(self):
        return 1

    def __eq__(self, other):
        return self.result


def _pair():
    return Asym(True), Asym(False)


yes, no = _pair()
assert (yes == no) is True
assert (no == yes) is False

# every construction route collapses the pair, not just `set.add`
yes, no = _pair()
seeded = {yes}
seeded.add(no)
assert len(seeded) == 1

yes, no = _pair()
assert len({yes, no}) == 1

yes, no = _pair()
assert len(set([yes, no])) == 1

yes, no = _pair()
assert len(frozenset([yes, no])) == 1

yes, no = _pair()
updated = {yes}
updated.update([no])
assert len(updated) == 1

# and the binary operators agree
yes, no = _pair()
assert len({yes} | {no}) == 1

yes, no = _pair()
assert len({yes} & {no}) == 1

# `&` walks the smaller side, and on a tie the right one, so that side's
# elements are the ones kept — visible through equal-but-distinct numbers
assert repr({1} & {1.0}) == '{1.0}'
assert repr({1.0} & {1}) == '{1}'
assert repr({1, 2} & {1.0}) == '{1.0}'
assert repr({1.0} & {1, 2}) == '{1.0}'

# === set-to-set algebra reuses each element's cached hash ===
# CPython takes the hash stored alongside an entry rather than calling
# `__hash__` again, so none of these operations run user hash code.
_hash_calls = []


class Counted:
    def __init__(self, n):
        self.n = n

    def __hash__(self):
        _hash_calls.append(self.n)
        return self.n

    def __eq__(self, other):
        return isinstance(other, Counted) and self.n == other.n


def _counted_pair():
    a = {Counted(1), Counted(2)}
    b = {Counted(2), Counted(3)}
    _hash_calls.clear()
    return a, b


a, b = _counted_pair()
assert len(a - b) == 1
assert _hash_calls == []

a, b = _counted_pair()
assert len(a & b) == 1
assert _hash_calls == []

a, b = _counted_pair()
assert len(a | b) == 3
assert _hash_calls == []

a, b = _counted_pair()
assert len(a ^ b) == 2
assert _hash_calls == []

a, b = _counted_pair()
assert a.issubset(b) is False
assert a.isdisjoint(b) is False
assert (a == b) is False
assert _hash_calls == []

a, b = _counted_pair()
a.update(b)
assert len(a) == 3
assert _hash_calls == []

a, b = _counted_pair()
assert len(set(a)) == 2
assert len(frozenset(a)) == 2
assert len(frozenset(a) - b) == 1
assert _hash_calls == []

# a frozenset source is copied the same way, hashes and all
a, b = _counted_pair()
frozen_a = frozenset(a)
_hash_calls.clear()
assert len(set(frozen_a)) == 2
assert len(frozenset(frozen_a)) == 2
assert len(frozen_a - b) == 1
assert _hash_calls == []

# the result holds the right element, and comparing two sets hashes nothing either
a = {Counted(1), Counted(2)}
b = {Counted(2), Counted(3)}
expected = {Counted(1)}
_hash_calls.clear()
assert (a - b) == expected
assert _hash_calls == []

# an arbitrary iterable on the right has no cached hashes, so it is hashed
a, b = _counted_pair()
assert len(a.difference(list(b))) == 1
assert _hash_calls == [2, 3]


# === a `__hash__` that mutates the set is never reached by set algebra ===
# Regression: these walked the left-hand set by index while re-hashing every
# element, so a `__hash__` clearing the set left the walk indexing past its end.
_armed = False


class Clearing:
    def __hash__(self):
        if _armed:
            clearing.clear()
        return 0


clearing = {Clearing(), Clearing()}
_armed = True
assert len(clearing - set()) == 2
assert len(clearing & clearing) == 2
assert len(clearing | set()) == 2
assert len(clearing ^ set()) == 2
assert len(set(clearing)) == 2
assert clearing.isdisjoint(set()) is True
assert clearing.issubset(clearing) is True
assert len(clearing) == 2

# the control: a membership probe does hash, so the same class empties the set
assert (Clearing() in clearing) is False
assert len(clearing) == 0


# === an `__eq__` that raises during insertion propagates ===
# Regression: building a fresh set probed the new table with an `__eq__` whose
# exception was discarded as "not equal", so colliding elements both landed and
# the operation returned a set where CPython raises.
_raising = False
_raising_eq_calls = []


class Raising:
    def __init__(self, n):
        self.n = n

    def __hash__(self):
        return 0

    def __eq__(self, other):
        if _raising:
            _raising_eq_calls.append(self.n)
            raise ValueError('boom')
        return isinstance(other, Raising) and self.n == other.n


def _capture_error(fn):
    """Runs `fn` and reports the exception it raised as `(type name, message)`."""
    try:
        fn()
    except Exception as exc:
        return type(exc).__name__, str(exc)
    return None


BOOM = ('ValueError', 'boom')

left = {Raising(1)}
right = {Raising(2)}
frozen = frozenset({Raising(3)})
mapping = {Raising(4): 4}
_raising = True

# operations that build the result by inserting into a fresh table
assert _capture_error(lambda: left | right) == BOOM
assert _capture_error(lambda: left.union(right)) == BOOM
assert _capture_error(lambda: frozen | right) == BOOM
assert _capture_error(lambda: {Raising(5), Raising(6)}) == BOOM
assert _capture_error(lambda: {Raising(n) for n in (7, 8)}) == BOOM
assert _capture_error(lambda: set([Raising(9), Raising(10)])) == BOOM
assert _capture_error(lambda: frozenset([Raising(11), Raising(12)])) == BOOM
assert _capture_error(lambda: mapping.keys() | right) == BOOM

# operations that probe an existing set already propagated, and still do
assert _capture_error(lambda: left & right) == BOOM
assert _capture_error(lambda: left - right) == BOOM
assert _capture_error(lambda: left ^ right) == BOOM
assert _capture_error(lambda: left.add(Raising(13))) == BOOM
assert _capture_error(lambda: left.update(right)) == BOOM

# the first raise ends the probe: `crowded` holds two colliding entries, but the
# insertion compares against one of them and gives up
_raising = False
crowded = {Raising(14), Raising(15)}
_raising = True

_raising_eq_calls.clear()
assert _capture_error(lambda: crowded | {Raising(16)}) == BOOM
assert len(_raising_eq_calls) == 1

_raising_eq_calls.clear()
assert _capture_error(lambda: crowded.union([Raising(17)])) == BOOM
assert len(_raising_eq_calls) == 1

# the left-hand set is unchanged by the failed operations
_raising = False
assert len(left) == 1
assert len(crowded) == 2


# === a failed update releases the entries it never reached ===
# Regression: `update` copied the source's entries out and consumed them in a
# plain loop, so a raising insertion abandoned the rest of the copies and their
# reference counts went with them.
class Tripwire:
    def __hash__(self):
        return 0

    def __eq__(self, other):
        raise ValueError('tripped')


class Colliding:
    def __hash__(self):
        return 0


TRIPPED = ('ValueError', 'tripped')


def _tripwire_target():
    return {Tripwire()}


assert _capture_error(lambda: _tripwire_target().update({Colliding(), Colliding()})) == TRIPPED
assert _capture_error(lambda: _tripwire_target().update(frozenset({Colliding(), Colliding()}))) == TRIPPED
assert _capture_error(lambda: _tripwire_target().update([Colliding(), Colliding()])) == TRIPPED
assert _capture_error(lambda: _tripwire_target().update(iter([Colliding(), Colliding()]))) == TRIPPED


def _ior_trip():
    target = _tripwire_target()
    target |= {Colliding(), Colliding()}


assert _capture_error(_ior_trip) == TRIPPED


# === a failed set construction releases the items it already took ===
# Regression: the set literal and `set(iterable)` built into an unguarded local,
# so an item that could not be inserted stranded every item before it.
class Plain:
    pass


UNHASHABLE = ('TypeError', "cannot use 'list' as a set element (unhashable type: 'list')")

assert _capture_error(lambda: {Plain(), [], Plain()}) == UNHASHABLE
assert _capture_error(lambda: set([Plain(), [], Plain()])) == UNHASHABLE
assert _capture_error(lambda: frozenset([Plain(), [], Plain()])) == UNHASHABLE
assert _capture_error(lambda: {x for x in (Plain(), [], Plain())}) == UNHASHABLE

# === a set key is looked up as the equal frozenset ===
nested = {frozenset({1, 2}), 3}
assert {1, 2} in nested
assert {2, 1} in frozenset(nested)
assert set() not in nested
assert nested.__contains__({1, 2})
assert frozenset([frozenset()]).__contains__(set())
assert not frozenset().__contains__({1})
nested.discard({9})
nested.remove({2, 1})
assert nested == {3}
try:
    nested.remove({9})
    assert False, 'expected KeyError'
except KeyError:
    pass
assert _capture_error(lambda: [{1}] in nested) == (
    'TypeError',
    "cannot use 'list' as a set element (unhashable type: 'list')",
)
# only `in`, `remove` and `discard` fall back: difference_update hashes the set strictly
nested = {frozenset({1}), 2}
assert _capture_error(lambda: nested.difference_update([{1}])) == (
    'TypeError',
    "cannot use 'set' as a set element (unhashable type: 'set')",
)
assert nested == {frozenset({1}), 2}

# === __contains__ as a bound method ===
contains = {1, 'a'}.__contains__
assert contains(1)
assert not contains(2)
assert frozenset([3]).__contains__(3)
assert set.__contains__({1}, 1)
assert not frozenset.__contains__(frozenset([2]), 3)
assert hasattr(set(), '__contains__')
assert hasattr(frozenset(), '__contains__')
assert _capture_error(lambda: set().__contains__()) == (
    'TypeError',
    'set.__contains__() takes exactly one argument (0 given)',
)
assert _capture_error(lambda: frozenset().__contains__(1, 2)) == (
    'TypeError',
    'frozenset.__contains__() takes exactly one argument (2 given)',
)
assert _capture_error(lambda: set().__contains__(k=1)) == ('TypeError', 'set.__contains__() takes no keyword arguments')
assert _capture_error(lambda: frozenset().__contains__(1, k=1)) == (
    'TypeError',
    'frozenset.__contains__() takes no keyword arguments',
)
assert _capture_error(lambda: set().add(x=1)) == ('TypeError', 'set.add() takes no keyword arguments')
assert _capture_error(lambda: set().__contains__([])) == (
    'TypeError',
    "cannot use 'list' as a set element (unhashable type: 'list')",
)

# === difference_update / intersection_update / symmetric_difference_update ===
s = {1, 2, 3}
assert s.difference_update([2]) is None
assert s == {1, 3}

s = {1, 2, 3, 4}
assert s.difference_update([1], (2,)) is None
assert s == {3, 4}

s = {1, 2, 3, 4}
assert s.intersection_update([2, 3, 4], (3, 4, 5)) is None
assert s == {3, 4}

# A repeated match does not count twice, and an unused item need not be hashable.
s = {1, 2}
repeated = iter([1, 1, 2, []])
s.intersection_update(repeated)
assert s == {1, 2}
assert list(repeated) == [[]]

s = {1, 2, 3}
assert s.symmetric_difference_update((2, 4)) is None
assert s == {1, 3, 4}

# Zero arguments leave the receiver unchanged.
s = {1, 2}
assert s.difference_update() is None
assert s == {1, 2}
assert s.intersection_update() is None
assert s == {1, 2}


# The receiver itself is handled without hashing or equality callbacks.
class NoSelfEq:
    def __init__(self, value):
        self.value = value

    def __hash__(self):
        return self.value

    def __eq__(self, other):
        raise AssertionError('self update called __eq__')


s = {NoSelfEq(1), NoSelfEq(2)}
s.intersection_update(s)
assert len(s) == 2
s.difference_update(s)
assert s == set()

s = {NoSelfEq(1), NoSelfEq(2)}
s.symmetric_difference_update(s)
assert s == set()

# All method forms accept arbitrary iterables.
s = {1, 2, 3, 4, 5, 6}
s.difference_update([1], (2,), (x for x in [3]), {4: 'value'}, frozenset({5}))
assert s == {6}

s = set('abcdef')
s.difference_update('ab')
assert s == set('cdef')

s = {1, 2, 3, 4}
s.intersection_update(x for x in [2, 3, 5])
assert s == {2, 3}
s.intersection_update({2: 'value', 9: 'other'}.keys())
assert s == {2}

s = set('abc')
s.intersection_update('bcd')
assert s == {'b', 'c'}

s = {1}
s.symmetric_difference_update([2, 2])
assert s == {1, 2}
s.symmetric_difference_update({2: 'value', 3: 'other'})
assert s == {1, 3}
s.symmetric_difference_update(frozenset({1, 4}))
assert s == {3, 4}

# Storage is replaced rather than the receiver, so aliases remain valid.
s = {1, 2, 3}
t = s
s.intersection_update([2, 3, 4])
assert t is s
assert t == {2, 3}

# The methods are available as unbound set methods too.
s = {1, 2, 3}
assert set.difference_update(s, [1]) is None
assert s == {2, 3}
assert set.intersection_update(s, [2]) is None
assert s == {2}
assert set.symmetric_difference_update(s, [3]) is None
assert s == {2, 3}

# Keyword arguments are rejected before processing positional values.
for fn, expected in [
    (lambda: set().difference_update(other=[]), 'set.difference_update() takes no keyword arguments'),
    (lambda: set().intersection_update(other=[]), 'set.intersection_update() takes no keyword arguments'),
    (
        lambda: set().symmetric_difference_update(other=[]),
        'set.symmetric_difference_update() takes no keyword arguments',
    ),
]:
    try:
        fn()
        assert False, 'expected TypeError'
    except TypeError as exc:
        assert str(exc) == expected

for fn, expected in [
    (
        lambda: set().symmetric_difference_update(),
        'set.symmetric_difference_update() takes exactly one argument (0 given)',
    ),
    (
        lambda: set().symmetric_difference_update([], []),
        'set.symmetric_difference_update() takes exactly one argument (2 given)',
    ),
]:
    try:
        fn()
        assert False, 'expected TypeError'
    except TypeError as exc:
        assert str(exc) == expected

# Earlier difference updates remain applied if a later argument fails.
s = {1, 2, 3}
try:
    s.difference_update([1], 5)
    assert False, 'expected TypeError'
except TypeError as exc:
    assert str(exc) == "'int' object is not iterable"
assert s == {2, 3}

# Intersection updates are atomic across all arguments.
s = {1, 2, 3}
try:
    s.intersection_update([1, 2], 5)
    assert False, 'expected TypeError'
except TypeError as exc:
    assert str(exc) == "'int' object is not iterable"
assert s == {1, 2, 3}

# Later arguments see the original receiver, not an intermediate result.
s = {1, 2, 3}
s.intersection_update([1, 2], s)
assert s == {1, 2}

# An equal element from a later set can have a different type.
s = {1}
s.intersection_update([2, True], s)
assert type(next(iter(s))) is int

try:
    {1}.difference_update([[]])
    assert False, 'expected TypeError'
except TypeError as exc:
    assert str(exc) == "cannot use 'list' as a set element (unhashable type: 'list')"


# An iterator that yields and then raises: difference_update keeps the removals
# made so far, the other two leave the receiver unchanged.
def _yield_then_raise(*values):
    yield from values
    raise ValueError('boom')


for method, expected in [
    ('difference_update', {2, 3}),
    ('intersection_update', {1, 2, 3}),
    ('symmetric_difference_update', {1, 2, 3}),
]:
    s = {1, 2, 3}
    try:
        getattr(s, method)(_yield_then_raise(1, 4))
        assert False, 'expected ValueError'
    except ValueError as exc:
        assert str(exc) == 'boom'
    assert s == expected, (method, s)

# frozenset remains immutable and exposes none of the update methods.
frozen = frozenset({1})
assert hasattr(frozen, 'difference_update') is False
assert hasattr(frozen, 'intersection_update') is False
assert hasattr(frozen, 'symmetric_difference_update') is False
try:
    frozen.difference_update([])
    assert False, 'expected AttributeError'
except AttributeError as exc:
    assert str(exc) == "'frozenset' object has no attribute 'difference_update'"
