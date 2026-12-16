# Tests for object.__new__ and Cls.__new__ safety and descriptor parity.


# === object() construction ===
sentinel = object()
other = object.__new__(object)
assert type(sentinel) is type(other) is object
assert sentinel.__class__ is object
assert sentinel is not other
assert sentinel == sentinel
assert sentinel != other
assert {sentinel: 'missing', other: 'other'}[sentinel] == 'missing'
assert bool(sentinel)
assert repr(sentinel).startswith('<object object at 0x')
assert str(sentinel) == repr(sentinel)
assert not hasattr(sentinel, '__dict__')
assert sentinel.__init__() is None
assert sentinel.__init_subclass__() is None
assert type(sentinel.__new__(object)) is object
init_name = '__init'
bound_init = getattr(sentinel, init_name + '__')
assert bound_init() is None

try:
    sentinel.value = 1
    assert False, 'expected AttributeError for object attribute assignment'
except AttributeError as err:
    assert str(err) == "'object' object has no attribute 'value' and no __dict__ for setting new attributes"


# === object.__new__ rejects built-in exception classes ===
for exc_cls in (BaseException, Exception, ValueError, KeyError):
    try:
        object.__new__(exc_cls)
        assert False, f'expected TypeError for {exc_cls}'
    except TypeError as err:
        assert str(err) == f'object.__new__({exc_cls.__name__}) is not safe, use {exc_cls.__name__}.__new__()'


# === object.__new__ excess-argument rules ===
class Bare:
    pass


try:
    object.__new__(Bare, 1)
    assert False, 'expected TypeError for Bare excess pos arg'
except TypeError as err:
    assert str(err) == 'Bare() takes no arguments'

try:
    object.__new__(Bare, k=1)
    assert False, 'expected TypeError for Bare excess kwarg'
except TypeError as err:
    assert str(err) == 'Bare() takes no arguments'


class OverridesInit:
    def __init__(self, x, y=2):
        self.x = x
        self.y = y


raw = object.__new__(OverridesInit, 10, y=20)
assert isinstance(raw, OverridesInit)
assert not hasattr(raw, 'x')


class OverridesNew:
    def __new__(cls, *args, **kwargs):
        return object.__new__(cls)


try:
    object.__new__(OverridesNew, 1)
    assert False, 'expected TypeError when __new__ is overridden'
except TypeError as err:
    assert str(err) == 'object.__new__() takes exactly one argument (the type to instantiate)'

try:
    object.__new__(OverridesNew, k=1)
    assert False, 'expected TypeError when __new__ is overridden with kwargs'
except TypeError as err:
    assert str(err) == 'object.__new__() takes exactly one argument (the type to instantiate)'


# === Descriptor / getattr parity for __new__, __init__, and mro ===
fn_bare_new = Bare.__new__
b_inst = fn_bare_new(Bare)
assert isinstance(b_inst, Bare)
assert Bare.__init__(b_inst) is None
assert b_inst.__init__() is None
fn_mro = Bare.mro
assert fn_mro() == [Bare, object]

# === Extended __new__, __init__, __init_subclass__, and custom __new__ instantiation ===
from collections import namedtuple
from dataclasses import dataclass
import decimal

NewPoint = namedtuple('NewPoint', ['x', 'y'])

for bad_call, expected_msg in [
    (lambda: object(1), 'object() takes no arguments'),
    (lambda: object(k=1), 'object() takes no arguments'),
    (lambda: object.__new__(), 'object.__new__(): not enough arguments'),
    (lambda: object.__new__(object, 1), 'object() takes no arguments'),
    (lambda: object.__new__(object, k=1), 'object() takes no arguments'),
    (
        lambda: object.__new__(decimal.DivisionByZero),
        'object.__new__(DivisionByZero) is not safe, use DivisionByZero.__new__()',
    ),
    (lambda: object.__new__(int), 'object.__new__(int) is not safe, use int.__new__()'),
    (lambda: object.__new__(type), 'object.__new__(type) is not safe, use type.__new__()'),
    (lambda: object.__new__(NewPoint), 'object.__new__(NewPoint) is not safe, use tuple.__new__()'),
    (lambda: object.__new__([1, 2]), 'object.__new__(X): X is not a type object (list)'),
    (lambda: object.__new__(42), 'object.__new__(X): X is not a type object (int)'),
    (
        lambda: object.__init__(),
        "descriptor '__init__' of 'object' object needs an argument",
    ),
    (
        lambda: object.__init__(decimal.Context(), 1),
        'object.__init__() takes exactly one argument (the instance to initialize)',
    ),
    (
        lambda: object.__init__(int, 1),
        'object.__init__() takes exactly one argument (the instance to initialize)',
    ),
    (
        lambda: object.__init__(sentinel, 1),
        'object.__init__() takes exactly one argument (the instance to initialize)',
    ),
    (
        lambda: Bare.__init__(Bare(), 1),
        'Bare.__init__() takes exactly one argument (the instance to initialize)',
    ),
    (
        lambda: Bare.__init_subclass__(1),
        'Bare.__init_subclass__() takes no arguments (1 given)',
    ),
    (
        lambda: Bare.__init_subclass__(k=1),
        'Bare.__init_subclass__() takes no keyword arguments',
    ),
    (
        lambda: int.__init_subclass__(1),
        'int.__init_subclass__() takes no arguments (1 given)',
    ),
    (
        lambda: ValueError.__init_subclass__(1),
        'ValueError.__init_subclass__() takes no arguments (1 given)',
    ),
    (
        lambda: type.__init_subclass__(1),
        'type.__init_subclass__() takes no arguments (1 given)',
    ),
]:
    try:
        bad_call()
        assert False, f'expected TypeError: {expected_msg}'
    except TypeError as err:
        assert str(err) == expected_msg, f'{err!r} != {expected_msg!r}'


class ReturnsList:
    def __new__(cls, x):
        return [x, x + 1]

    def __init__(self, x):
        assert False


assert ReturnsList(5) == [5, 6]


@dataclass
class DcWithNew:
    a: int
    b: str = 'ok'

    def __new__(cls, *args, **kwargs):
        inst = object.__new__(cls)
        inst.from_new = True
        return inst


dwn = DcWithNew(7)
assert dwn.a == 7 and dwn.b == 'ok' and dwn.from_new is True

# === object.__init__ ignores extra arguments for types built in __new__ ===
for immutable in (1, 'a', (1,), decimal.Decimal(1), frozenset()):
    assert object.__init__(immutable, 1) is None


# === Native object methods bind the original instance or its accessing class ===
class Child(Bare):
    pass


child = Child()
for receiver in (sentinel, child, 42, 'text', (1, 2)):
    assert receiver.__init__.__self__ is receiver
    assert receiver.__init__() is None
    assert receiver.__init_subclass__.__self__ is type(receiver)
    assert receiver.__init_subclass__() is None
    assert receiver.__setattr__.__self__ is receiver

assert Child.__init__ is object.__init__
assert Child.__setattr__ is object.__setattr__
assert super(Child, Child).__init__ is object.__init__
assert super(Child, child).__init_subclass__.__self__ is Child
assert super(Child, Child).__init_subclass__.__self__ is Child
super(Child, child).__setattr__('answer', 42)
assert child.answer == 42
assert (42).__init__(1, ignored=True) is None
assert int.__init__(42, 1) is None

for method in (Child.__init_subclass__, child.__init_subclass__, super(Child, child).__init_subclass__):
    try:
        method(1, ignored=True)
    except TypeError as exc:
        assert str(exc) == 'Child.__init_subclass__() takes no keyword arguments'
    else:
        assert False, 'expected a class-specific argument error'


# A slot wrapper stored in a Python namespace still binds under another name.
class Aliases:
    __init__ = object.__init__
    store = object.__setattr__


alias = Aliases()
assert Aliases.store is object.__setattr__
alias.store('answer', 42)
assert alias.answer == 42
alias.store = 'shadowed'
assert alias.store == 'shadowed'
