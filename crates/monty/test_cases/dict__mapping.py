from collections import defaultdict


# === Mapping keys take precedence over pair iteration, keywords come last ===
class Mapping:
    def keys(self):
        return iter(['a', 'b'])

    def __getitem__(self, key):
        return key.upper()

    def __iter__(self):
        raise AssertionError('mapping must not be iterated')


source = Mapping()
# Implicit subscription looks up the special method on the class.
setattr(source, '__getitem__', lambda key: 'shadow')
for target in (dict(source, b='override'), defaultdict(list, source, b='override')):
    if isinstance(target, defaultdict):
        assert target.default_factory is list
    assert target == {'a': 'A', 'b': 'override'}
    assert target.update(source) is None
    assert target == {'a': 'A', 'b': 'B'}
assert dict(source) == defaultdict(None, source) == {'a': 'A', 'b': 'B'}


# === Probe keys before calling it, falling back only on missing attributes ===
class KeysProperty:
    reads = 0

    @property
    def keys(self):
        self.reads += 1
        return lambda: ['key']

    def __getitem__(self, key):
        return self.reads


assert dict(KeysProperty()) == {'key': 2}


class Pairs:
    @property
    def keys(self):
        raise AttributeError('missing')

    def __iter__(self):
        return iter([('x', 1)])


assert dict(Pairs()) == {'x': 1}


class MissingSubscription:
    def keys(self):
        return ['x']


try:
    dict(MissingSubscription())
except TypeError as exc:
    assert str(exc) == "'MissingSubscription' object is not subscriptable"
else:
    assert False, 'expected TypeError'


class ItemDescriptor:
    def __get__(self, instance, owner):
        return lambda key: (instance is described, owner is Described, key)


class Described(Mapping):
    __getitem__ = ItemDescriptor()


described = Described()
assert dict(described) == {'a': (True, True, 'a'), 'b': (True, True, 'b')}


class BrokenMapping(Mapping):
    def __getitem__(self, key):
        if key == 'b':
            raise KeyError(key)
        return 1


partial = {}
try:
    partial.update(BrokenMapping(), extra=3)
except KeyError as exc:
    assert str(exc) == "'b'"
else:
    assert False, 'expected KeyError'
assert partial == {'a': 1}


class BadKeys:
    def keys(self):
        return 1


try:
    partial.update(BadKeys())
except TypeError as exc:
    assert str(exc) == 'BadKeys.keys() must return an iterable, not int'
else:
    assert False, 'expected TypeError'


class BrokenKeysIterator:
    def __iter__(self):
        return self

    def __next__(self):
        raise TypeError('bad next')


class BrokenKeys:
    def keys(self):
        return BrokenKeysIterator()


try:
    partial.update(BrokenKeys())
except TypeError as exc:
    assert str(exc) == 'bad next'
else:
    assert False, 'expected TypeError'
