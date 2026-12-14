# /// monty
# call-external = true
# ///
# `==`, `!=` and `hash()` run a class `__eq__` / `__hash__` in an ordinary frame, so it can suspend to the host.
from dataclasses import dataclass


class Remote:
    def __init__(self, v: int) -> None:
        self.v = v

    def __eq__(self, other: object) -> bool:
        return isinstance(other, Remote) and add_ints(self.v, 0) == other.v

    def __hash__(self) -> int:
        return add_ints(self.v, 1)


# === == and != suspend inside __eq__ ===
assert Remote(1) == Remote(1)
assert Remote(1) != Remote(2)
assert not (Remote(1) == Remote(2)), 'differing values are unequal'
assert not (Remote(1) != Remote(1)), '!= is the negation of __eq__'
assert (Remote(1) == 1) is False
assert Remote(1) != 1
assert 1 != Remote(1)
equal = Remote(3) == Remote(3)
assert equal is True

# === A bare assert suspends inside __eq__ too ===
assert Remote(5) == Remote(5)
assert Remote(5) != Remote(6)
try:
    assert Remote(5) == Remote(6)
    assert False, 'expected AssertionError'
except AssertionError:
    pass

# === hash() suspends inside __hash__ ===
assert hash(Remote(4)) == 5
assert hash(Remote(-5)) == hash(-4)


# === A non-bool __eq__ result is preserved by ==, truth-tested by != ===
class Tagged:
    def __eq__(self, other: object) -> str:
        return concat_strings('eq', '!')


assert (Tagged() == 0) == 'eq!'
assert (0 == Tagged()) == 'eq!'
assert (Tagged() != 0) is False


# === NotImplemented falls back to the reflected side, then identity ===
class Declines:
    def __eq__(self, other: object) -> object:
        add_ints(1, 2)
        return NotImplemented


d = Declines()
assert d == d
assert d != Declines()
assert (d == Tagged()) == 'eq!'
assert (Tagged() == d) == 'eq!'


# === A subclass overriding __eq__ is tried first ===
class Base:
    def __eq__(self, other: object) -> str:
        return 'base'


class Derived(Base):
    def __eq__(self, other: object) -> str:
        return concat_strings('der', 'ived')


assert (Base() == Derived()) == 'derived'
assert (Derived() == Base()) == 'derived'


# === Exceptions from __eq__ and __hash__ are catchable ===
class Raises:
    def __eq__(self, other: object) -> bool:
        add_ints(1, 2)
        raise ValueError('eq failed')

    def __hash__(self) -> int:
        add_ints(1, 2)
        raise KeyError('hash failed')


try:
    Raises() == 0
    assert False, 'expected ValueError'
except ValueError as exc:
    assert str(exc) == 'eq failed'

try:
    hash(Raises())
    assert False, 'expected KeyError'
except KeyError as exc:
    assert exc.args == ('hash failed',)


# === __hash__ must return an int ===
class BadHash:
    def __hash__(self) -> str:
        return concat_strings('a', 'b')


try:
    hash(BadHash())
    assert False, 'expected TypeError'
except TypeError as exc:
    assert str(exc) == '__hash__ method should return an integer'


class BoolHash:
    def __hash__(self) -> bool:
        return add_ints(0, 1) == 1


assert hash(BoolHash()) == 1


# === __eq__ = None raises when compared, and None __hash__ stays unhashable ===
class NoEq:
    __eq__ = None
    __hash__ = None


try:
    NoEq() == 0
    assert False, 'expected TypeError'
except TypeError as exc:
    assert str(exc) == "'NoneType' object is not callable"

try:
    hash(NoEq())
    assert False, 'expected TypeError'
except TypeError as exc:
    assert str(exc) == "unhashable type: 'NoEq'"


# === Other kinds of class member suspend too ===
# A plain function is called unbound; a closure and one with defaults are plain functions as well.
def make_closure_eq(offset: int):
    def __eq__(self: object, other: object) -> bool:
        return add_ints(offset, 0) == 0

    return __eq__


class ClosureEq:
    __eq__ = make_closure_eq(0)


class DefaultsEq:
    def __eq__(self, other: object, offset: int = 1) -> bool:
        return add_ints(offset, 0) == 1


assert ClosureEq() == 0
assert DefaultsEq() == 0
assert 0 == DefaultsEq()


# A staticmethod is not bound, so it goes through the binding helper.
class StaticEq:
    __eq__ = staticmethod(lambda other: add_ints(other, 0) == 7)
    __hash__ = staticmethod(lambda: add_ints(2, 3))


assert StaticEq() == 7
assert StaticEq() != 8
assert hash(StaticEq()) == 5


# === Generated dataclass methods and plain instances keep the native path ===
@dataclass(frozen=True)
class Point:
    x: int
    y: int


assert Point(1, 2) == Point(1, add_ints(1, 1))
assert Point(1, 2) != Point(2, 1)
assert hash(Point(1, 2)) == hash(Point(1, 2))


class Plain:
    pass


p = Plain()
assert p == p
assert p != Plain()
assert hash(p) == hash(p)
