from dataclasses import FrozenInstanceError, dataclass, field


# === Basic single inheritance ===
@dataclass
class Base:
    x: int
    y: int = 2


@dataclass
class Child(Base):
    z: int = 3


c = Child(1)
assert c.x == 1
assert c.y == 2
assert c.z == 3
assert list(Child.__dataclass_fields__.keys()) == ['x', 'y', 'z']
assert Child.__match_args__ == ('x', 'y', 'z')
assert repr(c) == 'Child(x=1, y=2, z=3)'
assert Child(1, 2, 3) == c
assert Child(1, 2, 4) != c
# Inherited (not redeclared) field objects are shared with the base.
assert Base.__dataclass_fields__['x'] is Child.__dataclass_fields__['x']

# Equality between parent and child instances is False because classes differ.
assert not (Base(1, 2) == Child(1, 2, 3))
assert not (Child(1, 2, 3) == Base(1, 2))


# === Multi-level inheritance ===
@dataclass
class GrandChild(Child):
    w: str = 'hi'


g = GrandChild(10, 20, 30)
assert list(GrandChild.__dataclass_fields__.keys()) == ['x', 'y', 'z', 'w']
assert GrandChild.__match_args__ == ('x', 'y', 'z', 'w')
assert repr(g) == "GrandChild(x=10, y=20, z=30, w='hi')"


# === Non-dataclass intermediate class ===
class Middle(Base):
    extra: int = 99


@dataclass
class SubMiddle(Middle):
    s: int = 4


sm = SubMiddle(1)
assert list(SubMiddle.__dataclass_fields__.keys()) == ['x', 'y', 's']
assert sm.x == 1
assert sm.y == 2
assert sm.s == 4
assert sm.extra == 99


# === Multiple inheritance and diamond follow reverse MRO order ===
@dataclass
class A:
    a: int = 1


@dataclass
class B:
    b: int = 2


@dataclass
class AB(A, B):
    c: int = 3


assert list(AB.__dataclass_fields__.keys()) == ['b', 'a', 'c']
assert AB.__match_args__ == ('b', 'a', 'c')
assert repr(AB()) == 'AB(b=2, a=1, c=3)'


@dataclass
class Root:
    r: int


@dataclass
class Left(Root):
    l: int


@dataclass
class Right(Root):
    ri: int


@dataclass
class Diamond(Left, Right):
    d: int


assert list(Diamond.__dataclass_fields__.keys()) == ['r', 'ri', 'l', 'd']
assert Diamond(1, 2, 3, 4) == Diamond(1, 2, 3, 4)


# === Redeclaring a field keeps its inherited position ===
@dataclass
class Redeclare(Base):
    x: int = 10
    w: int = 4


r = Redeclare()
assert list(Redeclare.__dataclass_fields__.keys()) == ['x', 'y', 'w']
assert Redeclare.__match_args__ == ('x', 'y', 'w')
assert repr(r) == 'Redeclare(x=10, y=2, w=4)'
assert Base.__dataclass_fields__['x'] is not Redeclare.__dataclass_fields__['x']
# Base is unaffected.
assert repr(Base(1)) == 'Base(x=1, y=2)'


# === Redeclaring with default_factory ===
@dataclass
class WithFactory(Base):
    y: list[int] = field(default_factory=lambda: [1, 2])


wf = WithFactory(5)
assert list(WithFactory.__dataclass_fields__.keys()) == ['x', 'y']
assert repr(wf) == 'WithFactory(x=5, y=[1, 2])'


# === Redeclaring a defaulted base field as non-default in base position ===
@dataclass
class DefaultBase:
    x: int = 1
    y: int = 2


@dataclass
class OverrideRequired(DefaultBase):
    x: int


or_inst = OverrideRequired(7)
assert list(OverrideRequired.__dataclass_fields__.keys()) == ['x', 'y']
assert repr(or_inst) == 'OverrideRequired(x=7, y=2)'


# === Non-default after default across inheritance raises TypeError ===
def bad_order():
    @dataclass
    class BadChild(DefaultBase):
        z: int


try:
    bad_order()
    assert False, 'expected TypeError for non-default after inherited default'
except TypeError as e:
    assert str(e) == "non-default argument 'z' follows default argument 'y'"


# === Inherited __post_init__ ===
@dataclass
class HookBase:
    x: int

    def __post_init__(self):
        self.doubled = self.x * 2


@dataclass
class HookChild(HookBase):
    y: int = 5


hc = HookChild(3)
assert hc.x == 3
assert hc.y == 5
assert hc.doubled == 6


@dataclass
class HookOverride(HookBase):
    y: int = 5

    def __post_init__(self):
        HookBase.__post_init__(self)
        self.total = self.doubled + self.y


ho = HookOverride(4)
assert ho.doubled == 8
assert ho.total == 13


# === Frozen inheritance ===
@dataclass(frozen=True)
class FrozenBase:
    x: int


@dataclass(frozen=True)
class FrozenChild(FrozenBase):
    y: int = 2


fc = FrozenChild(1)
assert list(FrozenChild.__dataclass_fields__.keys()) == ['x', 'y']
assert hash(fc) == hash((1, 2))
assert repr(fc) == 'FrozenChild(x=1, y=2)'

try:
    fc.x = 10
    assert False, 'expected FrozenInstanceError'
except FrozenInstanceError as e:
    assert str(e) == "cannot assign to field 'x'"

try:
    fc.y = 20
    assert False, 'expected FrozenInstanceError'
except FrozenInstanceError as e:
    assert str(e) == "cannot assign to field 'y'"


# Frozen mismatch raises TypeError.
def frozen_from_non_frozen():
    @dataclass(frozen=True)
    class BadFrozen(Base):
        a: int


try:
    frozen_from_non_frozen()
    assert False, 'expected TypeError'
except TypeError as e:
    assert str(e) == 'cannot inherit frozen dataclass from a non-frozen one'


def non_frozen_from_frozen():
    @dataclass
    class BadNonFrozen(FrozenBase):
        a: int


try:
    non_frozen_from_frozen()
    assert False, 'expected TypeError'
except TypeError as e:
    assert str(e) == 'cannot inherit non-frozen dataclass from a frozen one'


# A non-dataclass base with only __dataclass_params__ (no __dataclass_fields__)
# is ignored for frozen inheritance checks.
class ParamsOnly:
    __dataclass_params__ = DefaultBase.__dataclass_params__


@dataclass(frozen=True)
class FrozenFromParamsOnly(ParamsOnly):
    a: int


assert FrozenFromParamsOnly(1).a == 1
assert hash(FrozenFromParamsOnly(1)) == hash((1,))
