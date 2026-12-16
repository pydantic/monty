from collections import Counter, defaultdict

# === Immutable constructors receive the arguments after cls ===
assert int.__new__(int, 'ff', base=16) == 255
assert bool.__new__(bool, []) is False
assert float.__new__(float, '1.25') == 1.25
assert str.__new__(str, b'abc', encoding='ascii') == 'abc'
assert bytes.__new__(bytes, 'abc', 'ascii') == b'abc'
assert tuple.__new__(tuple, range(3)) == (0, 1, 2)
assert frozenset.__new__(frozenset, [1, 1, 2]) == frozenset({1, 2})


# Iterator acquisition can run Python code before the constructor finishes.
class Items:
    def __iter__(self):
        return iter([3, 4])


assert tuple.__new__(tuple, Items()) == (3, 4)
assert frozenset.__new__(frozenset, Items()) == frozenset({3, 4})

# === Mutable containers leave the arguments for __init__ ===
items = iter([1, 2])
assert list.__new__(list, items) == []
assert set.__new__(set, items) == set()
assert dict.__new__(dict, items, key=1) == {}
assert list(items) == [1, 2]
assert type(dict.__new__(Counter)) is Counter
mapping = defaultdict.__new__(defaultdict, list)
assert type(mapping) is defaultdict and mapping.default_factory is None


# === Explicit initialization mutates the allocated object ===
entries = dict.__new__(dict)
dict.__init__(entries, [('a', 1)], b=2)
entries.__init__({'b': 3})
assert entries == {'a': 1, 'b': 3}

members = set.__new__(set)
set.__init__(members, [1, 2])
assert members == {1, 2}
members.__init__([3])
assert members == {3}
members.__init__(members)
assert members == set()
try:
    members.__init__([1, []])
except TypeError as exc:
    assert str(exc) == "cannot use 'list' as a set element (unhashable type: 'list')"
else:
    assert False, 'expected TypeError'
assert members == {1}

counts = Counter.__new__(Counter)
Counter.__init__(counts, 'aba')
counts.__init__({'a': 3}, b=1)
assert counts == {'a': 5, 'b': 2}

defaultdict.__init__(mapping, list, a=[1])
assert mapping['missing'] == []
mapping.__init__(None, {'b': [2]})
assert mapping.default_factory is None
assert mapping == {'missing': [], 'a': [1], 'b': [2]}

for target, args, kwargs, message in [
    (entries, (1, 2), {'a': 3}, 'dict expected at most 1 argument, got 2'),
    (members, (1, 2), {'a': 3}, 'set() takes no keyword arguments'),
    (counts, (1, 2), {}, 'Counter.__init__() takes from 1 to 2 positional arguments but 3 were given'),
    (mapping, (1, 2), {}, 'first argument must be callable or None'),
    (mapping, (list, 1, 2), {}, 'dict expected at most 1 argument, got 2'),
]:
    try:
        target.__init__(*args, **kwargs)
    except TypeError as exc:
        assert str(exc) == message
    else:
        assert False, 'expected TypeError'
assert mapping.default_factory is list


# === Mapping initialization uses keys before iteration and applies keywords last ===
class Mapping:
    def keys(self):
        return iter(['a', 'b'])

    def __getitem__(self, key):
        return key.upper()

    def __iter__(self):
        raise AssertionError('mapping must not be iterated')


for target in (dict.__new__(dict), defaultdict.__new__(defaultdict)):
    if isinstance(target, defaultdict):
        target.__init__(list, Mapping(), b='override')
        assert target.default_factory is list
    else:
        target.__init__(Mapping(), b='override')
    assert target == {'a': 'A', 'b': 'override'}
    target.update(Mapping())
    assert target == {'a': 'A', 'b': 'B'}
assert dict(Mapping()) == defaultdict(None, Mapping()) == {'a': 'A', 'b': 'B'}


class KeysProperty:
    reads = 0

    @property
    def keys(self):
        self.reads += 1
        return lambda: ['key']

    def __getitem__(self, key):
        return self.reads


assert dict(KeysProperty()) == {'key': 2}


class BrokenMapping(Mapping):
    def __getitem__(self, key):
        if key == 'b':
            raise KeyError(key)
        return 1


partial = {}
try:
    partial.__init__(BrokenMapping(), extra=3)
except KeyError as exc:
    assert str(exc) == "'b'"
else:
    assert False, 'expected KeyError'
assert partial == {'a': 1}


class BadKeys:
    def keys(self):
        return 1


try:
    partial.__init__(BadKeys())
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


# === Exact dict sources carry their key hashes into sets ===
class Key:
    calls = 0

    def __hash__(self):
        Key.calls += 1
        return 42


key = Key()
source = {key: 1}
for make in (set, frozenset, set().__init__, set().update, dict().__init__):
    make(source)
assert Key.calls == 1
subclass = defaultdict(None, source)
Key.calls = 0
members.__init__(subclass)
assert Key.calls == 1
assert list(members) == [key]

# === Native slots and Python initializers report different receiver errors ===
for ctor in (list, dict, set, defaultdict):
    owner = 'collections.defaultdict' if ctor is defaultdict else ctor.__name__
    for args, message in [
        ((), f"descriptor '__init__' of '{owner}' object needs an argument"),
        ((1,), f"descriptor '__init__' requires a '{owner}' object but received a 'int'"),
    ]:
        try:
            ctor.__init__(*args)
        except TypeError as exc:
            assert str(exc) == message
        else:
            assert False, 'expected TypeError'

for args, message in [
    ((), "Counter.__init__() missing 1 required positional argument: 'self'"),
    ((1,), 'super(type, obj): obj (instance of int) is not an instance or subtype of type (Counter).'),
    (({},), 'super(type, obj): obj (instance of dict) is not an instance or subtype of type (Counter).'),
    ((dict,), 'super(type, obj): obj (type dict) is not an instance or subtype of type (Counter).'),
    ((1, 2, 3), 'Counter.__init__() takes from 1 to 2 positional arguments but 3 were given'),
]:
    try:
        Counter.__init__(*args)
    except TypeError as exc:
        assert str(exc) == message
    else:
        assert False, 'expected TypeError'


# === Saved constructors never bind a receiver ===
class Factory:
    create = int.__new__


create = Factory().create
assert create is int.__new__ is (1).__new__
assert create is not bool.__new__
assert create.__self__ is int
assert create.__module__ is None
assert create.__qualname__ == 'int.__new__'
assert create(int) == 0
assert True.__new__(bool, 1) is True

# === Validate cls before converting any argument ===
try:
    create(cls=int)
except TypeError as exc:
    assert str(exc) == 'int.__new__(): not enough arguments'
else:
    assert False

for args, message in [
    ((), 'int.__new__(): not enough arguments'),
    (([],), 'int.__new__(X): X is not a type object (list)'),
    ((str, []), 'int.__new__(str): str is not a subtype of int'),
    ((bool, []), 'int.__new__(bool) is not safe, use bool.__new__()'),
]:
    try:
        create(*args)
    except TypeError as exc:
        assert str(exc) == message, str(exc)
    else:
        assert False


# === Assigning a native __new__ keeps the inherited allocator ===
class Plain:
    __new__ = int.__new__


class Child(Plain):
    # CPython keeps object allocation despite the inherited int.__new__ signature.
    def __init__(self, value):  # pyright: ignore[reportInconsistentConstructor]
        self.value = value


assert Plain.__new__ is int.__new__
assert Plain.__new__(int, '42') == 42
assert type(Plain()) is Plain
assert Child(3).value == 3
assert type(object.__new__(Child, 3)) is Child


class Custom:
    def __new__(cls):
        return object.__new__(cls)


class Derived(Custom):
    __new__ = int.__new__


class Empty:
    __new__ = object.__new__


class Other:
    pass


class Mixed(Other, Custom):
    pass


class MixedChild(Mixed):
    __new__ = int.__new__


for call, message in [
    (lambda: Empty(1), 'Empty() takes no arguments'),
    (lambda: MixedChild(), 'int.__new__(MixedChild): MixedChild is not a subtype of int'),
    (lambda: Plain(1), 'Plain() takes no arguments'),
    (lambda: Plain.__new__(Plain), 'int.__new__(Plain): Plain is not a subtype of int'),
    (lambda: object.__new__(Plain, 1), 'Plain() takes no arguments'),
    (lambda: object.__init__(Plain(), 1), 'Plain.__init__() takes exactly one argument (the instance to initialize)'),
    (lambda: Derived(), 'int.__new__(Derived): Derived is not a subtype of int'),
]:
    try:
        call()
    except TypeError as exc:
        assert str(exc) == message, str(exc)
    else:
        assert False


# Explicit object slots behave like the defaults, including through inheritance.
class Defaults:
    __new__ = object.__new__
    __init__ = object.__init__


class Inherited(Defaults):
    pass


class NativeAlias:
    __new__ = int.__new__
    __init__ = object.__init__


for cls in (Defaults, Inherited, NativeAlias):
    assert type(cls()) is cls
    for allocate in (cls, lambda value: object.__new__(cls, value)):
        try:
            allocate(1)
        except TypeError as exc:
            assert str(exc) == f'{cls.__name__}() takes no arguments'
        else:
            assert False
    try:
        object.__init__(cls(), 1)
    except TypeError as exc:
        assert str(exc) == f'{cls.__name__}.__init__() takes exactly one argument (the instance to initialize)'
    else:
        assert False


def initialize(self, value):
    self.value = value


setattr(Defaults, '__init__', initialize)
assert getattr(Inherited(42), 'value') == 42
setattr(Defaults, '__init__', object.__init__)
assert type(Inherited()) is Inherited


# === Replacing a construction hook with a lookup hook, as Enum does ===
class Member:
    pass


class Branch(Member):
    pass


class Shadow(Member):
    __new__ = object.__new__


def allocate(cls, value):
    return object.__new__(cls)


def lookup(cls, value):
    return registry[value]


name = ''.join(['__', 'new__'])
setattr(Member, name, allocate)
registry = {1: Member(1), 2: Branch(2)}
setattr(Member, name, lookup)
assert Member(1) is registry[1]
assert Branch(2) is registry[2]
assert type(Shadow()) is Shadow

# A native wrapper preserves each class's previous allocation slot.
setattr(Member, name, int.__new__)
for cls in (Member, Branch):
    try:
        cls()
    except TypeError as exc:
        assert str(exc) == f'int.__new__({cls.__name__}): {cls.__name__} is not a subtype of int'
    else:
        assert False, 'expected TypeError'

delattr(Member, name)
assert type(Branch()) is Branch
setattr(Member, name, lookup)
delattr(Shadow, name)
assert Shadow(1) is registry[1]


# === The allocator is read through the class, including descriptor binding ===
class Allocator:
    def __get__(self, instance, owner):
        assert instance is None
        return lambda cls, value: (owner, cls, value)


setattr(Member, name, Allocator())
assert Branch(7) == (Branch, Branch, 7)
setattr(Member, name, classmethod(lambda owner, cls: (owner, cls)))
assert Branch() == (Branch, Branch)


class BrokenAllocator:
    def __get__(self, instance, owner):
        raise ValueError('allocator lookup failed')


setattr(Member, name, BrokenAllocator())
try:
    Branch([1], key=[2])
except ValueError as exc:
    assert str(exc) == 'allocator lookup failed'
else:
    assert False, 'expected ValueError'

# Explicit __new__ uses different arity wording from a direct type call.
for ctor, limit in ((int, 2), (str, 3)):
    args = [1] * (limit + 1)
    for call, message in (
        (lambda: ctor.__new__(ctor, *args), f'{ctor.__name__}() takes at most {limit} arguments ({len(args)} given)'),
        (lambda: ctor(*args), f'{ctor.__name__} expected at most {limit} arguments, got {len(args)}'),
    ):
        try:
            call()
        except TypeError as exc:
            assert str(exc) == message, str(exc)
        else:
            assert False

# === Positional-only constructors reject keywords before checking arity ===
for ctor in (float, tuple, frozenset):
    for args in ((), (1, 2)):
        try:
            ctor.__new__(ctor, *args, x=1)
        except TypeError as exc:
            assert str(exc) == f'{ctor.__name__}() takes no keyword arguments', str(exc)
        else:
            assert False
