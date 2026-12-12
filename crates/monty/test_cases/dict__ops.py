# === Dict literals ===
assert {} == {}
assert {'a': 1} == {'a': 1}
assert {'a': 1, 'b': 2} == {'a': 1, 'b': 2}
assert {1: 'a', 2: 'b'} == {1: 'a', 2: 'b'}

# === Dict length ===
assert len({}) == 0
assert len({'a': 1, 'b': 2, 'c': 3}) == 3

# === Dict equality ===
assert ({'a': 1, 'b': 2} == {'b': 2, 'a': 1}) == True
assert ({'a': 1} == {'a': 2}) == False

# === Dict subscript get ===
d = {'name': 'Alice', 'age': 30}
assert d['name'] == 'Alice'
assert d['age'] == 30

d = {1: 'one', 2: 'two'}
assert d[1] == 'one'

# The result must outlive the temporary dict that held its only reference.
assert {'items': [1, 2]}['items'] == [1, 2]
assert {-1: [3]}[-1] == [3]
assert {True: 'bool'}[1] == 'bool'
assert {2.0: 'float'}[2] == 'float'
assert {''.join(['pri', 'ce']): 42}['price'] == 42


# An earlier colliding key must get to compare before an exact integer hit.
class SubscriptCollision:
    def __init__(self):
        self.comparisons = 0

    def __hash__(self):
        return 1

    def __eq__(self, other):
        self.comparisons += 1
        return False


colliding = SubscriptCollision()
with_collision = {colliding: 'first', 1: 'second'}
colliding.comparisons = 0
assert with_collision[1] == 'second'
assert colliding.comparisons == 1

# === Dict subscript set ===
d = {'a': 1}
d['b'] = 2
assert d == {'a': 1, 'b': 2}

d = {'a': 1}
d['a'] = 99
assert d == {'a': 99}

# === Dict subscript augmented assignment ===
totals = {'photo': 1}
rtype = 'photo'
likes = 2
totals[rtype] += likes
assert totals == {'photo': 3}

calls = 0


def key():
    global calls
    calls += 1
    return 'photo'


totals = {'photo': 10}
totals[key()] += 5
assert totals == {'photo': 15}
assert calls == 1

captured_total = {'photo': 1}
captured_likes = 2


def apply_captured_increment():
    captured_total['photo'] += captured_likes


apply_captured_increment()
assert captured_total == {'photo': 3}

walrus_key = None
walrus_total = {'photo': 10}
walrus_total[(walrus_key := 'photo')] += 4
assert walrus_key == 'photo'
assert walrus_total == {'photo': 14}

try:
    missing = {}
    missing['photo'] += 1
    assert False, 'subscript += on a missing dict key should raise KeyError'
except KeyError as e:
    assert e.args == ('photo',)

try:
    existing = {'photo': 'a'}
    existing['photo'] += 1
    assert False, 'subscript += with incompatible operand types should raise TypeError'
except TypeError as e:
    assert e.args == ('can only concatenate str (not "int") to str',)
    assert existing == {'photo': 'a'}

# === Dict.get() method ===
d = {'a': 1, 'b': 2}
assert d.get('a') == 1
assert d.get('missing') is None
assert d.get('missing', 'default') == 'default'

# === Dict.pop() method ===
d = {'a': 1, 'b': 2}
assert d.pop('a') == 1
assert d == {'b': 2}

d = {'a': 1}
assert d.pop('missing', 'default') == 'default'

# === Dict with native immutable keys ===
d = {(1, 2): 'tuple', b'key': 'bytes'}
assert d[(1, 2)] == 'tuple'
assert d[b'key'] == 'bytes'

# Equal numeric types share hashes and address the same key.
d = {1: 'number'}
assert d[True] == 'number'
assert d[1.0] == 'number'

# === Dict repr ===
assert repr({}) == '{}'
assert repr({'a': 1}) == "{'a': 1}"

# === Dict self-reference ===
d = {}
d['self'] = d
assert d['self'] is d

d = {}
assert d.get('missing', d) is d

# === Dict unpacking (PEP 448) ===
a = {'x': 1, 'y': 2}
b = {'y': 99, 'z': 3}
assert {**a} == {'x': 1, 'y': 2}
assert {**a, **b} == {'x': 1, 'y': 99, 'z': 3}
assert {**a, 'y': 0} == {'x': 1, 'y': 0}
assert {'y': 0, **a} == {'y': 2, 'x': 1}
assert {**a, 'z': 3} == {'x': 1, 'y': 2, 'z': 3}
assert {**{}} == {}
assert {**a, **b, 'w': 4} == {'x': 1, 'y': 99, 'z': 3, 'w': 4}
assert list({**a, 'z': 3}.keys()) == ['x', 'y', 'z']

# === Dict unpack TypeError for non-mapping heap ref ===
# Unpacking a Ref that is NOT a dict (e.g. a list) should raise TypeError
try:
    x = {**[1, 2, 3]}
    assert False, 'expected TypeError'
except TypeError as e:
    assert str(e) == "'list' object is not a mapping", f'wrong error: {e}'

# === Duplicate literal keys: last value wins, replaced value is released ===
dup = {'k': [1], 'k': [2]}
assert dup == {'k': [2]}
assert len(dup) == 1

# === An equal key keeps the stored key and only replaces the value ===
# `True == 1 == 1.0`, so each dict below ends with one entry, under the key that was inserted first
assert repr({True: 'a', 1: 'b'}) == "{True: 'b'}"
assert repr({1: 'a', True: 'b', 1.0: 'c'}) == "{1: 'c'}"
assert repr({0: 'a', False: 'b', 0.0: 'c', -0.0: 'd'}) == "{0: 'd'}"
equal_pairs = [(True, 'a'), (1, 'b')]
assert repr(dict(equal_pairs)) == "{True: 'b'}"
assert repr({k: v for k, v in equal_pairs}) == "{True: 'b'}"
assert repr(dict.fromkeys([1, True, 1.0])) == '{1: None}'
int_key = {1: 'a'}
bool_key = {True: 'b'}
assert repr({**int_key, **bool_key}) == "{1: 'b'}"
assert repr(int_key | bool_key) == "{1: 'b'}"

numeric_keys: dict[float, str] = {1: 'a'}
numeric_keys[True] = 'b'
assert repr(numeric_keys) == "{1: 'b'}"
numeric_keys[1.0] += 'c'
assert repr(numeric_keys) == "{1: 'bc'}"
numeric_keys.update({True: 'd'})
assert repr(numeric_keys) == "{1: 'd'}"


class AlwaysEqual:
    def __eq__(self, other):
        return isinstance(other, AlwaysEqual)

    def __hash__(self):
        return 0


first_key = AlwaysEqual()
same_key = {first_key: 1}
same_key[AlwaysEqual()] = 2
assert len(same_key) == 1
assert next(iter(same_key)) is first_key
assert same_key[first_key] == 2

# === `in` / `not in` ===
# `in` on a dict tests its keys, never its values.
membership = {'a': 1, 'b': 2}
assert 'a' in membership
assert 'z' not in membership
assert 1 not in membership

# === `|` merges into a new dict, right operand winning ===
left = {'a': 1, 'b': 2}
right = {'b': 3, 'c': 4}
assert left | right == {'a': 1, 'b': 3, 'c': 4}
assert right | left == {'b': 2, 'c': 4, 'a': 1}
assert list(left | right) == ['a', 'b', 'c']
assert list(right | left) == ['b', 'c', 'a']
assert left == {'a': 1, 'b': 2}
assert right == {'b': 3, 'c': 4}
assert left | {} == left


# A right-hand key that collides with an existing one whose `__eq__` raises,
# so the merge fails partway through `right`
class CollidingKey:
    def __hash__(self):
        return 1

    def __eq__(self, other):
        raise ValueError('collide')


class SameHash:
    def __hash__(self):
        return 1


colliding_right = {SameHash(): 1, 'after': [2]}
try:
    {CollidingKey(): 0} | colliding_right
    assert False, 'expected ValueError'
except ValueError as exc:
    assert str(exc) == 'collide'
try:
    {CollidingKey(): 0}.update(colliding_right)
    assert False, 'expected ValueError'
except ValueError as exc:
    assert str(exc) == 'collide'
assert {} | right == right
assert (left | right) is not left
assert type(left | right) is dict

# === `|` rejects anything but a dict ===
for other in ([('c', 4)], {'c'}, None, 1):
    try:
        left | other
        assert False, 'expected TypeError'
    except TypeError as exc:
        assert str(exc) == f"unsupported operand type(s) for |: 'dict' and '{type(other).__name__}'"
try:
    [('c', 4)] | left
    assert False, 'expected TypeError'
except TypeError as exc:
    assert str(exc) == "unsupported operand type(s) for |: 'list' and 'dict'"

# === `|=` updates in place and accepts what update() accepts ===
target = {'a': 1}
alias = target
target |= {'a': 2, 'b': 3}
assert target is alias
assert target == {'a': 2, 'b': 3}
target |= [('c', 4), ('a', 5)]
assert target == {'a': 5, 'b': 3, 'c': 4}
target |= right.items()
assert target == {'a': 5, 'b': 3, 'c': 4}
target |= {}
assert target == {'a': 5, 'b': 3, 'c': 4}
try:
    target |= None
    assert False, 'expected TypeError'
except TypeError as exc:
    assert str(exc) == "'NoneType' object is not iterable"
try:
    target |= [('x', 1, 2)]
    assert False, 'expected ValueError'
except ValueError as exc:
    assert str(exc) == 'dictionary update sequence element #0 has length 3; 2 is required'
