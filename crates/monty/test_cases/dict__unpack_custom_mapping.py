# Custom mapping unpacking for `{**m}` and `f(**m)` via `m.keys()` + `m[k]`.


class Mapping:
    def __init__(self, data):
        self._data = data

    def keys(self):
        return list(self._data.keys())

    def __getitem__(self, key):
        return self._data[key]


class IterKeysMapping:
    def __init__(self, data):
        self._data = data

    def keys(self):
        for k in self._data:
            yield k

    def __getitem__(self, key):
        return self._data[key]


class InstanceKeysMapping:
    def __init__(self, data):
        self._data = data
        self.keys = lambda: tuple(self._data.keys())

    def __getitem__(self, key):
        return self._data[key]


class PropertyKeysMapping:
    def __init__(self, data):
        self._data = data

    @property
    def keys(self):
        return lambda: self._data.keys()

    def __getitem__(self, key):
        return self._data[key]


class NoKeys:
    pass


class NoKeysWithGetItem:
    def __getitem__(self, key):
        return key


class KeysRaisesAttrError:
    @property
    def keys(self):
        raise AttributeError('missing')


class NotCallableKeys:
    keys = 42


class NonIterKeys:
    def keys(self):
        return 42

    def __getitem__(self, key):
        return key


class NoGetItem:
    def keys(self):
        return ['a']


def collect(**kwargs):
    return kwargs


# === Dict literal unpacking `{**m}` ===
assert {**Mapping({})} == {}
assert {**Mapping({'a': 1, 'b': 2})} == {'a': 1, 'b': 2}
assert {'a': 0, **Mapping({'a': 1, 'b': 2}), 'c': 3} == {'a': 1, 'b': 2, 'c': 3}
assert {**Mapping({'a': 1, 'b': 2}), **Mapping({'b': 20, 'c': 30})} == {'a': 1, 'b': 20, 'c': 30}
assert {**Mapping({1: 'one', (2, 3): 'pair'})} == {1: 'one', (2, 3): 'pair'}
assert {**IterKeysMapping({'x': 10, 'y': 20})} == {'x': 10, 'y': 20}
assert {**InstanceKeysMapping({'k': 'v'})} == {'k': 'v'}
assert {**PropertyKeysMapping({'p': 7})} == {'p': 7}


# === Duplicate keys yielded by keys() overwrite in `{**m}` ===
class DupKeysMapping:
    def __init__(self):
        self.count = 0

    def keys(self):
        return ['a', 'a']

    def __getitem__(self, key):
        self.count += 1
        return self.count


assert {**DupKeysMapping()} == {'a': 2}

# === Function call unpacking `f(**m)` ===
assert collect(**Mapping({})) == {}
assert collect(**Mapping({'a': 1, 'b': 2})) == {'a': 1, 'b': 2}
assert collect(a=1, **Mapping({'b': 2})) == {'a': 1, 'b': 2}
assert collect(**Mapping({'a': 1}), **Mapping({'b': 2})) == {'a': 1, 'b': 2}
assert collect(**IterKeysMapping({'x': 10, 'y': 20})) == {'x': 10, 'y': 20}
assert collect(**InstanceKeysMapping({'k': 'v'})) == {'k': 'v'}
assert collect(**PropertyKeysMapping({'p': 7})) == {'p': 7}
assert dict(**Mapping({'a': 1, 'b': 2})) == {'a': 1, 'b': 2}

# === Duplicate key in `f(a=0, **m)` raises before calling `m['a']` ===
getitem_calls = []


class TrackingMapping:
    def __init__(self, keys):
        self._keys = keys

    def keys(self):
        return self._keys

    def __getitem__(self, key):
        getitem_calls.append(key)
        return 1


try:
    collect(a=0, **TrackingMapping(['a', 'b']))
    assert False, 'expected TypeError'
except TypeError as e:
    assert 'got multiple values for keyword argument' in str(e), f'wrong error: {e}'
    assert "'a'" in str(e), f'wrong error: {e}'
    assert getitem_calls == [], f'should not call __getitem__ for duplicate key, got {getitem_calls}'

# === Non-string key in `f(**m)` calls `m[k]` before raising `keywords must be strings` ===
non_str_calls = []


class NonStrKeyMapping:
    def keys(self):
        return [1]

    def __getitem__(self, key):
        non_str_calls.append(key)
        return 'val'


try:
    collect(**NonStrKeyMapping())
    assert False, 'expected TypeError'
except TypeError as e:
    assert str(e) == 'keywords must be strings', f'wrong error: {e}'
    assert non_str_calls == [1], f'expected __getitem__(1) before key check, got {non_str_calls}'

# === Missing `keys` attribute ===
for cls, name in [
    (NoKeys, 'NoKeys'),
    (NoKeysWithGetItem, 'NoKeysWithGetItem'),
    (KeysRaisesAttrError, 'KeysRaisesAttrError'),
]:
    try:
        {**cls()}
        assert False, f'expected TypeError for {{**{name}()}}'
    except TypeError as e:
        assert str(e) == f"'{name}' object is not a mapping", f'wrong error: {e}'

    try:
        collect(**cls())
        assert False, f'expected TypeError for collect(**{name}())'
    except TypeError as e:
        assert str(e) == f'Value after ** must be a mapping, not {name}', f'wrong error: {e}'

# === Non-callable `keys` ===
try:
    {**NotCallableKeys()}
    assert False, 'expected TypeError'
except TypeError as e:
    assert str(e) == "'int' object is not callable", f'wrong error: {e}'

try:
    collect(**NotCallableKeys())
    assert False, 'expected TypeError'
except TypeError as e:
    assert str(e) == "'int' object is not callable", f'wrong error: {e}'

# === `keys()` returning non-iterable ===
try:
    {**NonIterKeys()}
    assert False, 'expected TypeError'
except TypeError as e:
    assert str(e) == 'NonIterKeys.keys() must return an iterable, not int', f'wrong error: {e}'

try:
    collect(**NonIterKeys())
    assert False, 'expected TypeError'
except TypeError as e:
    assert str(e) == 'NonIterKeys.keys() must return an iterable, not int', f'wrong error: {e}'

# === Missing `__getitem__` ===
try:
    {**NoGetItem()}
    assert False, 'expected TypeError'
except TypeError as e:
    assert str(e) == "'NoGetItem' object is not subscriptable", f'wrong error: {e}'

try:
    collect(**NoGetItem())
    assert False, 'expected TypeError'
except TypeError as e:
    assert str(e) == "'NoGetItem' object is not subscriptable", f'wrong error: {e}'

# === Unhashable key ===
try:
    {**Mapping({'ok': 1})}

    class UnhashableKeyMapping:
        def keys(self):
            return [[]]

        def __getitem__(self, key):
            return 1

    {**UnhashableKeyMapping()}
    assert False, 'expected TypeError'
except TypeError as e:
    assert 'unhashable' in str(e), f'wrong error: {e}'

try:
    collect(**UnhashableKeyMapping())
    assert False, 'expected TypeError'
except TypeError as e:
    assert 'unhashable' in str(e), f'wrong error: {e}'


# === Exceptions in `keys()` and `__getitem__()` propagate ===
class KeysError:
    def keys(self):
        raise RuntimeError('keys boom')

    def __getitem__(self, key):
        return 1


class GetItemError:
    def keys(self):
        return ['a']

    def __getitem__(self, key):
        raise KeyError('missing key')


try:
    {**KeysError()}
    assert False, 'expected RuntimeError'
except RuntimeError as e:
    assert str(e) == 'keys boom'

try:
    collect(**GetItemError())
    assert False, 'expected KeyError'
except KeyError as e:
    assert str(e) == "'missing key'"


# === Method calls, lambdas, aliases, mixed *args/**m ===
class Greeter:
    def greet(self, greeting='hi', name='world'):
        return f'{greeting}, {name}'


assert Greeter().greet(**Mapping({'greeting': 'hello', 'name': 'monty'})) == 'hello, monty'
assert sorted([3, 1, 2], **Mapping({'reverse': True})) == [3, 2, 1]
assert (lambda **kw: kw)(**Mapping({'x': 1, 'y': 2})) == {'x': 1, 'y': 2}


def mixed(*args, **kwargs):
    return args, kwargs


assert mixed(*[1, 2], **Mapping({'a': 3}), b=4, **Mapping({'c': 5})) == ((1, 2), {'a': 3, 'b': 4, 'c': 5})
assert {**Mapping({'a': 1}), **{**Mapping({'b': 2, 'a': 10})}} == {'a': 10, 'b': 2}

# Alias reports the original function name on duplicate key.
alias = collect
try:
    alias(a=1, **Mapping({'a': 2}))
    assert False, 'expected TypeError'
except TypeError as e:
    assert 'collect() got multiple values for keyword argument' in str(e), f'wrong error: {e}'

# Duplicate keys yielded by a single custom mapping raise in `f(**m)` on the second occurrence.
dup = DupKeysMapping()
try:
    collect(**dup)
    assert False, 'expected TypeError'
except TypeError as e:
    assert 'got multiple values for keyword argument' in str(e), f'wrong error: {e}'
    assert dup.count == 1, f'expected second duplicate key not to call __getitem__, got {dup.count}'


# === `keys()` returning various iterable types ===
class StrKeysMapping:
    def keys(self):
        return 'ab'

    def __getitem__(self, key):
        return key.upper()


class DictKeysMapping:
    def keys(self):
        return {'x': 99, 'y': 88}

    def __getitem__(self, key):
        return f'v_{key}'


class CustomIter:
    def __init__(self, items):
        self._items = items
        self._i = 0

    def __iter__(self):
        return self

    def __next__(self):
        if self._i >= len(self._items):
            raise StopIteration
        item = self._items[self._i]
        self._i += 1
        return item


class CustomIterKeysMapping:
    def keys(self):
        return CustomIter(['p', 'q'])

    def __getitem__(self, key):
        return key + '!'


assert {**StrKeysMapping()} == {'a': 'A', 'b': 'B'}
assert collect(**StrKeysMapping()) == {'a': 'A', 'b': 'B'}
assert {**DictKeysMapping()} == {'x': 'v_x', 'y': 'v_y'}
assert {**CustomIterKeysMapping()} == {'p': 'p!', 'q': 'q!'}
assert collect(**CustomIterKeysMapping()) == {'p': 'p!', 'q': 'q!'}


# === `keys` via `@staticmethod`, `@classmethod` ===
class StaticKeysMapping:
    @staticmethod
    def keys():
        return ['s']

    def __getitem__(self, key):
        return 'from_static'


class ClassKeysMapping:
    _keys = ['c']

    @classmethod
    def keys(cls):
        return cls._keys

    def __getitem__(self, key):
        return 'from_class'


assert {**StaticKeysMapping()} == {'s': 'from_static'}
assert {**ClassKeysMapping()} == {'c': 'from_class'}


# === AttributeError raised inside `keys()` or `__getitem__()` becomes not-a-mapping ===
class KeysCallRaisesAttrError:
    def keys(self):
        raise AttributeError('inside keys')

    def __getitem__(self, key):
        return 1


class GetItemRaisesAttrError:
    def keys(self):
        return ['a']

    def __getitem__(self, key):
        raise AttributeError('inside getitem')


class GetItemRaisesStopIter:
    def keys(self):
        return ['a', 'b']

    def __getitem__(self, key):
        raise StopIteration('not end of loop')


for cls, name in [
    (KeysCallRaisesAttrError, 'KeysCallRaisesAttrError'),
    (GetItemRaisesAttrError, 'GetItemRaisesAttrError'),
]:
    try:
        {**cls()}
        assert False, f'expected TypeError for {{**{name}()}}'
    except TypeError as e:
        assert str(e) == f"'{name}' object is not a mapping", f'wrong error: {e}'

    try:
        collect(**cls())
        assert False, f'expected TypeError for collect(**{name}())'
    except TypeError as e:
        assert str(e) == f'Value after ** must be a mapping, not {name}', f'wrong error: {e}'

try:
    {**GetItemRaisesStopIter()}
    assert False, 'expected StopIteration'
except StopIteration as e:
    assert str(e) == 'not end of loop', f'wrong error: {e}'

try:
    collect(**GetItemRaisesStopIter())
    assert False, 'expected StopIteration'
except StopIteration as e:
    assert str(e) == 'not end of loop', f'wrong error: {e}'

# === Mutable value identity preserved ===
marker = [1, 2, 3]
assert {**Mapping({'m': marker})}['m'] is marker
assert collect(**Mapping({'m': marker}))['m'] is marker


# === Non-callable `keys = None` ===
class NoneKeys:
    keys = None


try:
    {**NoneKeys()}
    assert False, 'expected TypeError'
except TypeError as e:
    assert str(e) == "'NoneType' object is not callable", f'wrong error: {e}'

try:
    collect(**NoneKeys())
    assert False, 'expected TypeError'
except TypeError as e:
    assert str(e) == "'NoneType' object is not callable", f'wrong error: {e}'

# === Builtin non-mappings keep expected errors ===
for bad, name in [(1, 'int'), ('abc', 'str'), ([1, 2], 'list'), (None, 'NoneType')]:
    try:
        {**bad}
        assert False, f'expected TypeError for {{**{name}}}'
    except TypeError as e:
        assert str(e) == f"'{name}' object is not a mapping", f'wrong error: {e}'

    try:
        collect(**bad)
        assert False, f'expected TypeError for collect(**{name})'
    except TypeError as e:
        assert str(e) == f'Value after ** must be a mapping, not {name}', f'wrong error: {e}'


# === Key __hash__ AttributeError propagates rather than becoming not-a-mapping ===
class HashAttrErrorKey:
    def __hash__(self):
        raise AttributeError('hash attr error')


class HashAttrErrorMapping:
    def keys(self):
        return [HashAttrErrorKey()]

    def __getitem__(self, key):
        return 1


try:
    {**HashAttrErrorMapping()}
    assert False, 'expected AttributeError'
except AttributeError as e:
    assert str(e) == 'hash attr error', f'wrong error: {e}'

try:
    collect(**HashAttrErrorMapping())
    assert False, 'expected AttributeError'
except AttributeError as e:
    assert str(e) == 'hash attr error', f'wrong error: {e}'
