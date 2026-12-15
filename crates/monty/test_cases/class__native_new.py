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
