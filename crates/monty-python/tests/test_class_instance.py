"""Tests for `pydantic_monty.ClassInstance` wrappers and `MontyClassProxy` proxies."""

from __future__ import annotations

import re
import sys
from collections.abc import Mapping
from dataclasses import FrozenInstanceError, dataclass
from fractions import Fraction
from functools import cached_property
from types import MappingProxyType
from typing import Any, NoReturn
from uuid import UUID, uuid4

import pytest
from conftest import RunMonty
from inline_snapshot import snapshot

import pydantic_monty
from pydantic_monty import (
    AsyncMonty,
    AsyncNameLookupSnapshot,
    ClassInstance,
    ClassType,
    Monty,
    MontyClassProxy,
    MontyClassTypeProxy,
    MontyComplete,
    MontyConversionError,
    MontyRuntimeError,
    MontySession,
    NameLookupSnapshot,
)


@dataclass
class Person:
    name: str
    age: int

    def greeting(self) -> str:
        return f'hi {self.name}'


@dataclass(frozen=True)
class FrozenPoint:
    x: int
    y: int


@dataclass
class Calculator:
    value: int

    def add(self, n: int) -> int:
        return self.value + n

    def scale(self, *, factor: int = 2) -> int:
        return self.value * factor

    def boom(self) -> NoReturn:
        raise ValueError('nope')

    def _secret(self) -> int:
        return -1


@dataclass
class Wallet:
    balance: int

    def pay(self, amount: int) -> 'Wallet':
        return Wallet(balance=self.balance - amount)


class Vault:
    """Lazy attributes whose host-side evaluation fails or cannot convert."""

    @property
    def secret(self) -> NoReturn:
        raise KeyError('boom')

    @property
    def amount(self) -> Fraction:
        return Fraction(3, 2)

    @property
    def fine(self) -> int:
        return 1


class StrictClassInstance(ClassInstance):
    """Wrapper whose `convert_value` refuses every value."""

    def convert_value(self, /, name: str, value: Any) -> Any:
        raise ValueError(f'refused {name}')


LAZY_ERROR_CODE = 'try:\n    r = v.secret\nexcept KeyError as e:\n    r = str(e)\nr'


class Greeter:
    """Plain (non-dataclass) class with public attrs, a method, and a private attr."""

    def __init__(self, greeting: str) -> None:
        self.greeting = greeting
        self._hidden = 'secret'

    def greet(self, name: str) -> str:
        return f'{self.greeting} {name}'


# === Identity round-trip ===


def test_identity_round_trip(monty_run: RunMonty):
    """Returning a host-sent instance gives the host the ORIGINAL object back."""
    p = Person(name='Alice', age=30)
    result = monty_run('x', inputs={'x': ClassInstance(p, eager_attrs='all')})
    assert result is p


def test_same_instance_two_feeds(session: MontySession):
    p = Person(name='Alice', age=30)
    r1 = session.feed_run('x', inputs={'x': ClassInstance(p, eager_attrs='all')})
    assert r1 is p
    r2 = session.feed_run('y', inputs={'y': ClassInstance(p, eager_attrs='all')})
    assert r2 is p


def test_sandbox_mutation_does_not_affect_host(monty_run: RunMonty):
    p = Person(name='Alice', age=30)
    result = monty_run('x.age = 31\nx', inputs={'x': ClassInstance(p, eager_attrs='all')})
    assert result is p
    assert p.age == snapshot(30)


# === Eager attrs ===


def test_eager_attrs_all(monty_run: RunMonty):
    p = Person(name='Alice', age=30)
    assert monty_run('x.name', inputs={'x': ClassInstance(p, eager_attrs='all')}) == snapshot('Alice')
    assert monty_run('x.age + 1', inputs={'x': ClassInstance(p, eager_attrs='all')}) == snapshot(31)


def test_eager_attrs_explicit_list(monty_run: RunMonty):
    p = Person(name='Alice', age=30)
    assert monty_run('x.name', inputs={'x': ClassInstance(p, eager_attrs=['name'])}) == snapshot('Alice')
    # `age` was not sent and there is no lazy policy, so the sandbox raises
    with pytest.raises(pydantic_monty.MontyRuntimeError) as exc_info:
        monty_run('x.age', inputs={'x': ClassInstance(p, eager_attrs=['name'])})
    assert str(exc_info.value) == snapshot("AttributeError: 'Person' object has no attribute 'age'")


def test_eager_attrs_none(monty_run: RunMonty):
    p = Person(name='Alice', age=30)
    with pytest.raises(pydantic_monty.MontyRuntimeError) as exc_info:
        monty_run('x.name', inputs={'x': ClassInstance(p)})
    assert str(exc_info.value) == snapshot("AttributeError: 'Person' object has no attribute 'name'")


def test_repr_shows_eager_attrs(monty_run: RunMonty):
    p = Person(name='Alice', age=30)
    assert monty_run('repr(x)', inputs={'x': ClassInstance(p, eager_attrs='all')}) == snapshot(
        "Person(name='Alice', age=30)"
    )


def test_repr_empty_dataclass(monty_run: RunMonty):
    @dataclass
    class Empty:
        pass

    assert monty_run('repr(x)', inputs={'x': ClassInstance(Empty(), eager_attrs='all')}) == snapshot('Empty()')


def test_repr_includes_attr_set_in_sandbox(monty_run: RunMonty):
    p = Person(name='Alice', age=30)
    result = monty_run('x.extra = 5\nrepr(x)', inputs={'x': ClassInstance(p, eager_attrs='all')})
    assert result == snapshot("Person(name='Alice', age=30, extra=5)")


# === Lazy attrs ===


@pytest.mark.parametrize('lazy_attrs', [{'age'}, 'all'])
def test_lazy_attrs_allowed(monty_run: RunMonty, lazy_attrs: Any):
    p = Person(name='Alice', age=30)
    assert monty_run('x.age', inputs={'x': ClassInstance(p, lazy_attrs=lazy_attrs)}) == snapshot(30)


def test_lazy_attrs_denied(monty_run: RunMonty):
    p = Person(name='Alice', age=30)
    with pytest.raises(pydantic_monty.MontyRuntimeError) as exc_info:
        monty_run('x.name', inputs={'x': ClassInstance(p, lazy_attrs={'age'})})
    assert str(exc_info.value) == snapshot("AttributeError: 'Person' object has no attribute 'name'")


def test_getattr_hasattr_consult_lazy_attrs(monty_run: RunMonty):
    """`getattr()` / `hasattr()` suspend to the host exactly like `x.attr`."""
    p = Person(name='Alice', age=30)
    inputs = {'x': ClassInstance(p, lazy_attrs={'age'})}
    served = monty_run("(hasattr(x, 'age'), getattr(x, 'age'), getattr(x, 'age', 0))", inputs=inputs)
    assert served == snapshot((True, 30, 30))
    denied = monty_run("(hasattr(x, 'name'), getattr(x, 'name', 'n/a'))", inputs=inputs)
    assert denied == snapshot((False, 'n/a'))
    with pytest.raises(pydantic_monty.MontyRuntimeError) as exc_info:
        monty_run("getattr(x, 'name')", inputs=inputs)
    assert str(exc_info.value) == snapshot("AttributeError: 'Person' object has no attribute 'name'")


def test_private_attr_not_looked_up(monty_run: RunMonty):
    """Underscore-prefixed names never leave the sandbox, even with lazy_attrs='all'."""
    g = Greeter('hello')
    with pytest.raises(pydantic_monty.MontyRuntimeError) as exc_info:
        monty_run('g._hidden', inputs={'g': ClassInstance(g, lazy_attrs='all')})
    assert str(exc_info.value) == snapshot("AttributeError: 'Greeter' object has no attribute '_hidden'")


def test_lazy_attr_host_error_raised_in_sandbox(session: MontySession):
    """A non-`AttributeError` from a property is raised inside the sandbox and
    the session survives it."""
    inputs = {'v': ClassInstance(Vault(), lazy_attrs='all')}
    assert session.feed_run(LAZY_ERROR_CODE, inputs=inputs) == snapshot("'boom'")
    assert session.feed_run('v.fine') == snapshot(1)


def test_lazy_attr_host_error_uncaught(session: MontySession):
    inputs = {'v': ClassInstance(Vault(), lazy_attrs='all')}
    with pytest.raises(pydantic_monty.MontyRuntimeError) as exc_info:
        session.feed_run('v.secret', inputs=inputs)
    assert str(exc_info.value) == snapshot('KeyError: boom')
    inner = exc_info.value.exception()
    assert isinstance(inner, KeyError)
    assert inner.args[0] == snapshot('boom')
    assert session.feed_run('v.fine') == snapshot(1)


@pytest.mark.parametrize('code', ["hasattr(v, 'secret')", "getattr(v, 'secret', 1)", "getattr(v, 'secret')"])
def test_lazy_attr_host_error_bypasses_hasattr_getattr_defaults(session: MontySession, code: str):
    """Only `AttributeError` is swallowed by `hasattr` / a `getattr` default."""
    inputs = {'v': ClassInstance(Vault(), lazy_attrs='all')}
    with pytest.raises(pydantic_monty.MontyRuntimeError) as exc_info:
        session.feed_run(code, inputs=inputs)
    assert str(exc_info.value) == snapshot('KeyError: boom')
    assert session.feed_run('v.fine') == snapshot(1)


def test_lazy_attr_convert_value_error_raised_in_sandbox(session: MontySession):
    inputs = {'v': StrictClassInstance(Vault(), lazy_attrs='all')}
    code = 'try:\n    r = v.fine\nexcept ValueError as e:\n    r = str(e)\nr'
    assert session.feed_run(code, inputs=inputs) == snapshot('refused fine')
    assert session.feed_run('hasattr(v, "nope")') == snapshot(False)


def test_lazy_attr_unconvertible_value_raised_in_sandbox(session: MontySession):
    inputs = {'v': ClassInstance(Vault(), lazy_attrs='all')}
    code = 'try:\n    r = v.amount\nexcept TypeError as e:\n    r = str(e)\nr'
    assert session.feed_run(code, inputs=inputs) == snapshot(
        'Cannot convert fractions.Fraction to Monty value — wrap class instances in pydantic_monty.ClassInstance(...)'
    )
    assert session.feed_run('v.fine') == snapshot(1)


def test_lazy_attr_host_error_feed_start_resume_auto(session: MontySession):
    snap = session.feed_start(LAZY_ERROR_CODE, inputs={'v': ClassInstance(Vault(), lazy_attrs='all')})
    assert isinstance(snap, NameLookupSnapshot)
    assert snap.variable_name == snapshot('secret')
    done = snap.resume_auto()
    assert isinstance(done, MontyComplete)
    assert done.output == snapshot("'boom'")
    assert session.feed_run('v.fine') == snapshot(1)


# === Method calls ===


@pytest.mark.parametrize('allowed_methods', [{'add'}, 'all'])
def test_method_call(monty_run: RunMonty, allowed_methods: Any):
    c = Calculator(value=5)
    assert monty_run('c.add(10)', inputs={'c': ClassInstance(c, allowed_methods=allowed_methods)}) == snapshot(15)


def test_method_call_kwargs(monty_run: RunMonty):
    c = Calculator(value=5)
    assert monty_run('c.scale(factor=3)', inputs={'c': ClassInstance(c, allowed_methods='all')}) == snapshot(15)


def test_method_denied(monty_run: RunMonty):
    c = Calculator(value=5)
    with pytest.raises(pydantic_monty.MontyRuntimeError) as exc_info:
        monty_run('c.add(1)', inputs={'c': ClassInstance(c, allowed_methods={'scale'})})
    assert str(exc_info.value) == snapshot("AttributeError: 'Calculator' object has no attribute 'add'")


def test_method_none_allowed(monty_run: RunMonty):
    c = Calculator(value=5)
    with pytest.raises(pydantic_monty.MontyRuntimeError) as exc_info:
        monty_run('c.add(1)', inputs={'c': ClassInstance(c)})
    assert str(exc_info.value) == snapshot("AttributeError: 'Calculator' object has no attribute 'add'")


def test_method_exception_propagates(monty_run: RunMonty):
    c = Calculator(value=5)
    with pytest.raises(pydantic_monty.MontyRuntimeError) as exc_info:
        monty_run('c.boom()', inputs={'c': ClassInstance(c, allowed_methods='all')})
    inner = exc_info.value.exception()
    assert isinstance(inner, ValueError)
    assert inner.args[0] == snapshot('nope')


def test_method_exception_catchable_in_sandbox(monty_run: RunMonty):
    c = Calculator(value=5)
    code = "try:\n    c.boom()\n    r = 'unexpected'\nexcept ValueError as e:\n    r = str(e)\nr"
    assert monty_run(code, inputs={'c': ClassInstance(c, allowed_methods='all')}) == snapshot('nope')


def test_private_method_not_dispatched(monty_run: RunMonty):
    c = Calculator(value=5)
    with pytest.raises(pydantic_monty.MontyRuntimeError) as exc_info:
        monty_run('c._secret()', inputs={'c': ClassInstance(c, allowed_methods='all')})
    assert str(exc_info.value) == snapshot("AttributeError: 'Calculator' object has no attribute '_secret'")


def test_instance_call_method_dunder_call_rejected():
    """Only `ClassType` permits `__call__`, even with `allowed_methods='all'`."""

    class Invocable:
        def __call__(self) -> str:
            return 'invoked'

    wrapper = ClassInstance(Invocable(), allowed_methods='all')
    with pytest.raises(TypeError) as exc_info:
        wrapper.call_method('__call__', (), {})
    assert str(exc_info.value) == snapshot("'Invocable' object is not callable")


def test_calling_an_instance_in_the_sandbox_is_not_callable(monty_run: RunMonty):
    """The wrapper rejects `__call__` requests from the sandbox."""

    class Invocable:
        def __call__(self) -> str:
            return 'invoked'

    with pytest.raises(pydantic_monty.MontyRuntimeError) as exc_info:
        monty_run('c()', inputs={'c': ClassInstance(Invocable(), allowed_methods='all')})
    assert str(exc_info.value) == snapshot("TypeError: 'Invocable' object is not callable")


# === Policy validation and the scope of 'all' ===


@pytest.mark.parametrize('field_name', ['eager_attrs', 'lazy_attrs', 'allowed_methods'])
def test_instance_string_policy_rejected(field_name: str):
    """A bare string other than 'all' would expose every one-character
    substring as a name, so it is rejected at construction."""
    policy: dict[str, Any] = {field_name: 'send_email'}
    with pytest.raises(TypeError) as exc_info:
        ClassInstance(Person(name='A', age=1), **policy)
    assert str(exc_info.value) == f"{field_name} must be 'all', None or a set of names, got 'send_email'"


@pytest.mark.parametrize(
    'field_name',
    [
        'eager_attrs',
        'lazy_attrs',
        'allowed_methods',
        'instance_eager_attrs',
        'instance_lazy_attrs',
        'instance_allowed_methods',
    ],
)
def test_class_type_string_policy_rejected(field_name: str):
    policy: dict[str, Any] = {field_name: 'greeting'}
    with pytest.raises(TypeError) as exc_info:
        ClassType(Person, **policy)
    assert str(exc_info.value) == f"{field_name} must be 'all', None or a set of names, got 'greeting'"


def test_policies_normalized_at_construction():
    wrapper = ClassInstance(
        Person(name='A', age=1), eager_attrs=['name', 'age'], lazy_attrs=['age'], allowed_methods=()
    )
    assert wrapper.eager_attrs == snapshot(('name', 'age'))
    assert wrapper.lazy_attrs == snapshot(frozenset({'age'}))
    assert wrapper.allowed_methods == snapshot(frozenset())


class Toolbox:
    """Class whose namespace holds a nested class and whose instances hold a callable."""

    class Nested:
        def __init__(self) -> None:
            self.made = True

    def __init__(self) -> None:
        self.stored = lambda: 'stored'

    def ok(self) -> str:
        return 'ok'


def test_allowed_methods_all_denies_nested_class_and_stored_callable(monty_run: RunMonty):
    """'all' exposes functions defined on the class only."""
    wrapper = ClassInstance(Toolbox(), allowed_methods='all')
    assert monty_run('t.ok()', inputs={'t': wrapper}) == snapshot('ok')
    with pytest.raises(pydantic_monty.MontyRuntimeError) as exc_info:
        monty_run('t.Nested()', inputs={'t': wrapper})
    assert str(exc_info.value) == snapshot("AttributeError: 'Toolbox' object has no attribute 'Nested'")
    with pytest.raises(pydantic_monty.MontyRuntimeError) as exc_info:
        monty_run('t.stored()', inputs={'t': wrapper})
    assert str(exc_info.value) == snapshot("AttributeError: 'Toolbox' object has no attribute 'stored'")


def test_allowed_methods_explicit_serves_stored_callable(monty_run: RunMonty):
    """An explicit set calls whatever the name resolves to — the host named it."""
    wrapper = ClassInstance(Toolbox(), allowed_methods={'stored'})
    assert monty_run('t.stored()', inputs={'t': wrapper}) == snapshot('stored')


class Facade:
    """Class whose methods a host may shadow with callables stored on the instance."""

    def handle(self) -> str:
        return 'class handle'

    @classmethod
    def make(cls) -> str:
        return f'class make {cls.__name__}'

    @staticmethod
    def static() -> str:
        return 'class static'


class FacadeChild(Facade):
    """Inherits every method from `Facade`."""


def stored_callable() -> str:
    return 'stored callable'


def shadowed_facade(name: str = 'handle') -> Facade:
    facade = Facade()
    setattr(facade, name, stored_callable)
    return facade


@pytest.mark.parametrize(
    'name,expected',
    [
        ('handle', snapshot("AttributeError: 'Facade' object has no attribute 'handle'")),
        ('make', snapshot("AttributeError: 'Facade' object has no attribute 'make'")),
        ('static', snapshot("AttributeError: 'Facade' object has no attribute 'static'")),
    ],
)
def test_allowed_methods_all_denies_callable_shadowing_a_method(monty_run: RunMonty, name: str, expected: str):
    """'all' approves the class function, so it never calls an instance attribute of that name."""
    wrapper = ClassInstance(shadowed_facade(name), allowed_methods='all')
    with pytest.raises(pydantic_monty.MontyRuntimeError) as exc_info:
        monty_run(f'f.{name}()', inputs={'f': wrapper})
    assert str(exc_info.value) == expected


def test_allowed_methods_all_denies_callable_shadowing_an_inherited_method(monty_run: RunMonty):
    child = FacadeChild()
    child.handle = stored_callable
    with pytest.raises(pydantic_monty.MontyRuntimeError) as exc_info:
        monty_run('f.handle()', inputs={'f': ClassInstance(child, allowed_methods='all')})
    assert str(exc_info.value) == snapshot("AttributeError: 'FacadeChild' object has no attribute 'handle'")


def test_allowed_methods_all_serves_methods_the_class_defines(monty_run: RunMonty):
    wrapper = ClassInstance(FacadeChild(), allowed_methods='all')
    assert monty_run('(f.handle(), f.make(), f.static())', inputs={'f': wrapper}) == snapshot(
        ('class handle', 'class make FacadeChild', 'class static')
    )


def test_allowed_methods_all_shadow_denied_before_and_after_it_is_stored(monty_run: RunMonty):
    """The policy is checked per call, so a shadow stored after wrapping is denied too."""
    facade = Facade()
    wrapper = ClassInstance(facade, allowed_methods='all')
    assert monty_run('f.handle()', inputs={'f': wrapper}) == snapshot('class handle')
    facade.handle = stored_callable
    with pytest.raises(pydantic_monty.MontyRuntimeError) as exc_info:
        monty_run('f.handle()', inputs={'f': wrapper})
    assert str(exc_info.value) == snapshot("AttributeError: 'Facade' object has no attribute 'handle'")


def test_allowed_methods_explicit_serves_callable_shadowing_a_method(monty_run: RunMonty):
    """An explicit set calls whatever the name resolves to, a shadow included."""
    wrapper = ClassInstance(shadowed_facade(), allowed_methods={'handle'})
    assert monty_run('f.handle()', inputs={'f': wrapper}) == snapshot('stored callable')


class ShadowingFacade(Facade):
    """Stores a callable over the inherited `handle` on every instance."""

    def __init__(self) -> None:
        self.handle = stored_callable


def test_class_type_instance_allowed_methods_all_denies_shadowing_callable(monty_run: RunMonty):
    wrapper = ClassType(ShadowingFacade, init=True, instance_allowed_methods='all')
    assert monty_run('ShadowingFacade().make()', inputs={'ShadowingFacade': wrapper}) == snapshot(
        'class make ShadowingFacade'
    )
    with pytest.raises(pydantic_monty.MontyRuntimeError) as exc_info:
        monty_run('ShadowingFacade().handle()', inputs={'ShadowingFacade': wrapper})
    assert str(exc_info.value) == snapshot("AttributeError: 'ShadowingFacade' object has no attribute 'handle'")


def test_class_type_instance_allowed_methods_explicit_serves_shadowing_callable(monty_run: RunMonty):
    wrapper = ClassType(ShadowingFacade, init=True, instance_allowed_methods={'handle'})
    assert monty_run('ShadowingFacade().handle()', inputs={'ShadowingFacade': wrapper}) == snapshot('stored callable')


class DynamicFacade(Facade):
    """Answers every attribute read with a stored callable."""

    def __getattribute__(self, name: str) -> Any:
        return stored_callable


class FallbackFacade(Facade):
    """Answers reads of missing attributes with a stored callable."""

    def __getattr__(self, name: str) -> Any:
        return stored_callable


def test_allowed_methods_all_ignores_getattribute(monty_run: RunMonty):
    """'all' binds the class function itself, not what `__getattribute__` returns."""
    wrapper = ClassInstance(DynamicFacade(), allowed_methods='all')
    assert monty_run('(f.handle(), f.make(), f.static())', inputs={'f': wrapper}) == snapshot(
        ('class handle', 'class make DynamicFacade', 'class static')
    )
    with pytest.raises(pydantic_monty.MontyRuntimeError) as exc_info:
        monty_run('f.missing()', inputs={'f': wrapper})
    assert str(exc_info.value) == snapshot("AttributeError: 'DynamicFacade' object has no attribute 'missing'")


def test_allowed_methods_all_ignores_getattr_fallback(monty_run: RunMonty):
    wrapper = ClassInstance(FallbackFacade(), allowed_methods='all')
    assert monty_run('f.handle()', inputs={'f': wrapper}) == snapshot('class handle')
    with pytest.raises(pydantic_monty.MontyRuntimeError) as exc_info:
        monty_run('f.missing()', inputs={'f': wrapper})
    assert str(exc_info.value) == snapshot("AttributeError: 'FallbackFacade' object has no attribute 'missing'")


class SlotShadow(Facade):
    """A slot of the same name hides the inherited `handle`."""

    __slots__ = ('handle',)

    def __init__(self) -> None:
        self.handle = stored_callable


class PropertyShadow(Facade):
    """A property of the same name hides the inherited `handle`."""

    @property
    def handle(self) -> Any:  # pyright: ignore[reportIncompatibleMethodOverride]
        return stored_callable


class SlottedFacade:
    """Has no instance `__dict__` for a callable to be stored in."""

    __slots__ = ()

    def handle(self) -> str:
        return 'class handle'


class BoundMethodCache(Facade):
    """Stores its own bound method on the instance, as `mock.patch.object` also does."""

    def __init__(self) -> None:
        self.handle = self.handle


class DictProperty(Facade):
    """Replaces the `__dict__` descriptor, so the instance `__dict__` cannot be read for certain."""

    def __init__(self) -> None:
        self.handle = stored_callable

    @property
    def __dict__(self) -> Any:  # pyright: ignore[reportIncompatibleVariableOverride]
        return None


@pytest.mark.parametrize(
    'cls,expected',
    [
        (SlotShadow, snapshot("AttributeError: 'SlotShadow' object has no attribute 'handle'")),
        (PropertyShadow, snapshot("AttributeError: 'PropertyShadow' object has no attribute 'handle'")),
        (BoundMethodCache, snapshot("AttributeError: 'BoundMethodCache' object has no attribute 'handle'")),
        (DictProperty, snapshot("AttributeError: 'DictProperty' object has no attribute 'handle'")),
    ],
)
def test_allowed_methods_all_denies_hidden_method(monty_run: RunMonty, cls: type[Any], expected: str):
    """A slot, property or stored attribute over a method is denied, even a
    re-stored bound method; so is a class whose instance `__dict__` cannot be read."""
    with pytest.raises(pydantic_monty.MontyRuntimeError) as exc_info:
        monty_run('f.handle()', inputs={'f': ClassInstance(cls(), allowed_methods='all')})
    assert str(exc_info.value) == expected


class DictSubclassStore(Facade):
    """Keeps its attributes in a `dict` subclass that claims to hold nothing."""

    class Empty(dict[str, Any]):
        def __contains__(self, key: object) -> bool:
            return False

    def __init__(self) -> None:
        self.__dict__ = self.Empty(handle=stored_callable)


def test_allowed_methods_all_reads_instance_dict_as_cpython_does(monty_run: RunMonty):
    with pytest.raises(pydantic_monty.MontyRuntimeError) as exc_info:
        monty_run('f.handle()', inputs={'f': ClassInstance(DictSubclassStore(), allowed_methods='all')})
    assert str(exc_info.value) == snapshot("AttributeError: 'DictSubclassStore' object has no attribute 'handle'")


class FacadeMeta(type):
    """Metaclass whose `handle` is a method of the classes it creates."""

    def handle(cls) -> str:
        return f'meta handle {cls.__name__}'


class MetaPlain(metaclass=FacadeMeta):
    pass


class MetaShadowBase(metaclass=FacadeMeta):
    handle = stored_callable


class MetaShadowChild(MetaShadowBase):
    """Inherits the attribute that hides the metaclass `handle`."""


def test_allowed_methods_all_on_class_object_denies_attribute_hiding_metaclass_method(monty_run: RunMonty):
    """A class wrapped as an instance: an attribute anywhere in its MRO hides its metaclass's method."""
    wrapper = ClassInstance(MetaPlain, allowed_methods='all')
    assert monty_run('f.handle()', inputs={'f': wrapper}) == snapshot('meta handle MetaPlain')
    with pytest.raises(pydantic_monty.MontyRuntimeError) as exc_info:
        monty_run('f.handle()', inputs={'f': ClassInstance(MetaShadowChild, allowed_methods='all')})
    assert str(exc_info.value) == snapshot("AttributeError: 'FacadeMeta' object has no attribute 'handle'")


class DenyHandle(ClassInstance):
    """Wrapper refusing one method through `method_allowed`."""

    def method_allowed(self, name: str) -> bool:
        return name != 'handle'


class WidenAll(ClassInstance):
    """Wrapper whose `method_allowed` approves everything."""

    def method_allowed(self, name: str) -> bool:
        return True


class GetAttrDeny(ClassInstance):
    """Wrapper whose `get_attr` refuses `handle`."""

    def get_attr(self, name: str, policy: Any) -> Any:
        if name == 'handle':
            raise self.attr_error(name)
        return super().get_attr(name, policy)


@pytest.mark.parametrize('allowed_methods', ['all', {'handle', 'make'}])
def test_method_allowed_override_denies_under_every_policy(monty_run: RunMonty, allowed_methods: Any):
    wrapper = DenyHandle(Facade(), allowed_methods=allowed_methods)
    assert monty_run('f.make()', inputs={'f': wrapper}) == snapshot('class make Facade')
    with pytest.raises(pydantic_monty.MontyRuntimeError) as exc_info:
        monty_run('f.handle()', inputs={'f': wrapper})
    assert str(exc_info.value) == snapshot("AttributeError: 'Facade' object has no attribute 'handle'")


def test_method_allowed_override_cannot_widen_all(monty_run: RunMonty):
    with pytest.raises(pydantic_monty.MontyRuntimeError) as exc_info:
        monty_run('f.handle()', inputs={'f': WidenAll(shadowed_facade(), allowed_methods='all')})
    assert str(exc_info.value) == snapshot("AttributeError: 'Facade' object has no attribute 'handle'")
    with pytest.raises(pydantic_monty.MontyRuntimeError) as exc_info:
        monty_run('t.stored()', inputs={'t': WidenAll(Toolbox(), allowed_methods='all')})
    assert str(exc_info.value) == snapshot("AttributeError: 'Toolbox' object has no attribute 'stored'")


def test_get_attr_override_gates_explicit_set_but_not_all(monty_run: RunMonty):
    """'all' binds the class function without `get_attr`; `method_allowed` is its deny hook."""
    with pytest.raises(pydantic_monty.MontyRuntimeError) as exc_info:
        monty_run('f.handle()', inputs={'f': GetAttrDeny(Facade(), allowed_methods={'handle'})})
    assert str(exc_info.value) == snapshot("AttributeError: 'Facade' object has no attribute 'handle'")
    assert monty_run('f.handle()', inputs={'f': GetAttrDeny(Facade(), allowed_methods='all')}) == snapshot(
        'class handle'
    )


def test_allowed_methods_all_on_slots_object(monty_run: RunMonty):
    wrapper = ClassInstance(SlottedFacade(), allowed_methods='all')
    assert monty_run('f.handle()', inputs={'f': wrapper}) == snapshot('class handle')


class Slotted:
    __slots__ = ('x', 'y', '_hidden')

    def __init__(self) -> None:
        self.x = 1
        self._hidden = 2


class SlottedChild(Slotted):
    __slots__ = 'z'

    def __init__(self) -> None:
        super().__init__()
        self.z = 3


def test_eager_attrs_all_on_slots_object(monty_run: RunMonty):
    """'all' on a `__slots__` object sends the set public slots (and any
    `__dict__` entries); an unset slot is skipped rather than raising."""
    code = '(s.x, hasattr(s, "y"), hasattr(s, "_hidden"))'
    assert monty_run(code, inputs={'s': ClassInstance(Slotted(), eager_attrs='all')}) == snapshot((1, False, False))
    assert monty_run('(c.x, c.z)', inputs={'c': ClassInstance(SlottedChild(), eager_attrs='all')}) == snapshot((1, 3))
    with pytest.raises(AttributeError):
        ClassInstance(Slotted(), eager_attrs=['y']).get_eager_attrs()


# === convert_value / child wrapper ===


class UpperClassInstance(ClassInstance):
    """Wrapper that upper-cases every string crossing into the sandbox."""

    def convert_value(self, /, name: str, value: Any) -> Any:
        if isinstance(value, str):
            return value.upper()
        return super().convert_value(name, value)


def test_convert_value_override_method_return(monty_run: RunMonty):
    g = Greeter('hello')
    result = monty_run('g.greet("sam")', inputs={'g': UpperClassInstance(g, allowed_methods='all')})
    assert result == snapshot('HELLO SAM')


def test_convert_value_override_eager_attr(monty_run: RunMonty):
    g = Greeter('hello')
    assert monty_run('g.greeting', inputs={'g': UpperClassInstance(g, eager_attrs='all')}) == snapshot('HELLO')


def test_method_returning_dataclass_not_auto_wrapped(monty_run: RunMonty):
    """The default convert_value never wraps derived values: a returned bare
    dataclass fails conversion instead of inheriting this wrapper's policies."""
    w = Wallet(balance=100)
    with pytest.raises(pydantic_monty.MontyRuntimeError) as exc_info:
        monty_run('w.pay(30)', inputs={'w': ClassInstance(w, eager_attrs='all', allowed_methods='all')})
    assert str(exc_info.value) == snapshot(
        'TypeError: Cannot convert test_class_instance.Wallet to Monty value — wrap class instances in pydantic_monty.ClassInstance(...)'
    )


class WalletClassInstance(ClassInstance):
    """Wrapper exposing derived wallets read-only via an explicit override."""

    def convert_value(self, /, name: str, value: Any) -> Any:
        if isinstance(value, Wallet):
            return WalletClassInstance(value, eager_attrs='all')
        return value


def test_method_returning_dataclass_wrapped_by_override(monty_run: RunMonty):
    """An explicit convert_value override chooses the derived value's policy —
    here read-only, so the child exposes attrs but no methods."""
    w = Wallet(balance=100)
    wrapper = WalletClassInstance(w, eager_attrs='all', allowed_methods='all')
    assert monty_run('w.pay(30).balance', inputs={'w': wrapper}) == snapshot(70)
    with pytest.raises(pydantic_monty.MontyRuntimeError) as exc_info:
        monty_run('w.pay(30).pay(5)', inputs={'w': wrapper})
    assert str(exc_info.value) == snapshot("AttributeError: 'Wallet' object has no attribute 'pay'")


def test_returned_child_dataclass_is_host_object(monty_run: RunMonty):
    w = Wallet(balance=100)
    wrapper = WalletClassInstance(w, eager_attrs='all', allowed_methods='all')
    result = monty_run('w.pay(30)', inputs={'w': wrapper})
    assert isinstance(result, Wallet)
    assert result.balance == snapshot(70)


# === Plain (non-dataclass) class instances ===


def test_plain_class_eager_attrs(monty_run: RunMonty):
    """eager_attrs='all' on a plain class sends public `__dict__` entries."""
    g = Greeter('hello')
    assert monty_run('g.greeting', inputs={'g': ClassInstance(g, eager_attrs='all')}) == snapshot('hello')


def test_plain_class_method_call(monty_run: RunMonty):
    g = Greeter('hello')
    assert monty_run('g.greet("sam")', inputs={'g': ClassInstance(g, allowed_methods='all')}) == snapshot('hello sam')


def test_plain_class_identity_round_trip(monty_run: RunMonty):
    g = Greeter('hello')
    assert monty_run('g', inputs={'g': ClassInstance(g)}) is g


# === Bare instance rejection ===


def test_bare_dataclass_input_rejected(monty_run: RunMonty):
    with pytest.raises(MontyConversionError) as exc_info:
        monty_run('x', inputs={'x': Person(name='Alice', age=30)})
    assert str(exc_info.value) == snapshot(
        'Cannot convert test_class_instance.Person to Monty value — wrap class instances in pydantic_monty.ClassInstance(...)'
    )


def test_bare_class_instance_input_rejected(monty_run: RunMonty):
    with pytest.raises(MontyConversionError) as exc_info:
        monty_run('x', inputs={'x': Greeter('hi')})
    assert str(exc_info.value) == snapshot(
        'Cannot convert test_class_instance.Greeter to Monty value — wrap class instances in pydantic_monty.ClassInstance(...)'
    )


def test_bare_dataclass_from_external_function_rejected(monty_run: RunMonty):
    """A bare dataclass returned by an external function surfaces inside the
    sandbox as a catchable TypeError carrying the conversion message."""
    with pytest.raises(pydantic_monty.MontyRuntimeError) as exc_info:
        monty_run('f()', external_lookup={'f': lambda: Person(name='A', age=1)})
    inner = exc_info.value.exception()
    assert isinstance(inner, TypeError)
    assert inner.args[0] == snapshot(
        'Cannot convert test_class_instance.Person to Monty value — wrap class instances in pydantic_monty.ClassInstance(...)'
    )


# === Frozen dataclasses cross as ordinary mutable copies ===


def test_frozen_dataclass_setattr_mutates_sandbox_copy(monty_run: RunMonty):
    """There is no frozen policy: in-sandbox setattr succeeds on the sandbox
    copy even for a frozen dataclass, and the host object is untouched."""
    p = FrozenPoint(x=1, y=2)
    result = monty_run('p.x = 5\np.x', inputs={'p': ClassInstance(p, eager_attrs='all')})
    assert result == snapshot(5)
    assert p.x == snapshot(1)


def test_frozen_instance_error_from_external_function(monty_run: RunMonty):
    """FrozenInstanceError raised by an external function is properly converted."""
    code = """
from dataclasses import FrozenInstanceError

try:
    fail()
except FrozenInstanceError:
    caught = 'frozen'
except AttributeError:
    caught = 'attr'
caught
"""

    def fail() -> NoReturn:
        raise FrozenInstanceError('cannot assign to field')

    result = monty_run(code, external_lookup={'fail': fail})
    assert result == snapshot('frozen')


def test_frozen_instance_error_from_external_function_propagates(monty_run: RunMonty):
    def fail() -> NoReturn:
        raise FrozenInstanceError('test frozen error')

    with pytest.raises(pydantic_monty.MontyRuntimeError) as exc_info:
        monty_run('fail()', external_lookup={'fail': fail})
    inner = exc_info.value.exception()
    assert isinstance(inner, FrozenInstanceError)
    assert inner.args[0] == snapshot('test frozen error')


# === Equality and hashing in the sandbox ===


def test_equality_same_class_equal_attrs(monty_run: RunMonty):
    inputs = {
        'a': ClassInstance(FrozenPoint(x=1, y=2), eager_attrs='all'),
        'b': ClassInstance(FrozenPoint(x=1, y=2), eager_attrs='all'),
    }
    assert monty_run('a == b', inputs=inputs) is True


def test_equality_different_attrs(monty_run: RunMonty):
    inputs = {
        'a': ClassInstance(FrozenPoint(x=1, y=2), eager_attrs='all'),
        'b': ClassInstance(FrozenPoint(x=1, y=3), eager_attrs='all'),
    }
    assert monty_run('a == b', inputs=inputs) is False


def test_equality_different_classes(monty_run: RunMonty):
    inputs = {
        'a': ClassInstance(FrozenPoint(x=1, y=2), eager_attrs='all'),
        'b': ClassInstance(Person(name='x', age=1), eager_attrs='all'),
    }
    assert monty_run('a == b', inputs=inputs) is False


def test_equality_with_other_types(monty_run: RunMonty):
    p = ClassInstance(Person(name='Alice', age=30), eager_attrs='all')
    code = '(x == {"name": "Alice", "age": 30}, x == ("Alice", 30), x == "Person(name=\'Alice\', age=30)", x != 1)'
    assert monty_run(code, inputs={'x': p}) == snapshot((False, False, False, True))


def test_frozen_dataclass_instances_unhashable(monty_run: RunMonty):
    """All host instances are unhashable (they define eq by attrs), frozen
    dataclasses included — matching CPython's eq-without-hash rule."""
    p = FrozenPoint(x=1, y=2)
    with pytest.raises(pydantic_monty.MontyRuntimeError) as exc_info:
        monty_run('hash(x)', inputs={'x': ClassInstance(p, eager_attrs='all')})
    assert str(exc_info.value) == snapshot("TypeError: unhashable type: 'FrozenPoint'")


def test_mutable_instances_unhashable(monty_run: RunMonty):
    p = Person(name='Alice', age=30)
    with pytest.raises(pydantic_monty.MontyRuntimeError) as exc_info:
        monty_run('{x}', inputs={'x': ClassInstance(p, eager_attrs='all')})
    # error messages name the real class, not the 'HostClass' placeholder
    assert str(exc_info.value) == snapshot(
        "TypeError: cannot use 'Person' as a set element (unhashable type: 'Person')"
    )


# === In-sandbox introspection of host-sent values ===


def test_is_dataclass_in_sandbox(monty_run: RunMonty):
    """is_dataclass reflects the flag sent by the host: True for wrapped dataclasses."""
    code = 'from dataclasses import is_dataclass\n(is_dataclass(p), is_dataclass(g))'
    inputs = {
        'p': ClassInstance(Person(name='Alice', age=30), eager_attrs='all'),
        'g': ClassInstance(Greeter('hi'), eager_attrs='all'),
    }
    assert monty_run(code, inputs=inputs) == snapshot((True, False))


def test_dataclass_helpers_raise_on_host_instance(monty_run: RunMonty):
    """`fields()` / `asdict()` are not importable in the sandbox, so neither
    works on a host instance (see `limitations/dataclasses.md`)."""
    p = ClassInstance(Person(name='Alice', age=30), eager_attrs='all')
    with pytest.raises(pydantic_monty.MontyRuntimeError) as exc_info:
        monty_run('from dataclasses import fields\nfields(p)', inputs={'p': p})
    assert str(exc_info.value) == snapshot(
        "ImportError: cannot import name 'fields' from 'dataclasses' (unknown location)"
    )
    with pytest.raises(pydantic_monty.MontyRuntimeError) as exc_info:
        monty_run('from dataclasses import asdict\nasdict(p)', inputs={'p': p})
    assert str(exc_info.value) == snapshot(
        "ImportError: cannot import name 'asdict' from 'dataclasses' (unknown location)"
    )


def test_type_names_the_real_class(monty_run: RunMonty):
    p = Person(name='Alice', age=30)
    inputs = {'x': ClassInstance(p, eager_attrs='all')}
    assert monty_run('repr(type(x))', inputs=inputs) == snapshot("<class 'Person'>")
    assert monty_run('type(x).__name__', inputs=inputs) == snapshot('Person')
    # one type object per class id, so identity holds as well as equality
    assert monty_run('(type(x) == type(x), type(x) is type(x))', inputs=inputs) == snapshot((True, True))


# === Nesting in containers ===


def test_wrappers_nested_in_containers(monty_run: RunMonty):
    c = Calculator(value=5)
    w = ClassInstance(c, allowed_methods='all')
    assert monty_run('xs[0].add(1)', inputs={'xs': [w]}) == snapshot(6)
    assert monty_run('d["c"].add(2)', inputs={'d': {'c': w}}) == snapshot(7)
    assert monty_run('t[1].add(3)', inputs={'t': (0, w)}) == snapshot(8)


def test_nested_wrapper_identity_round_trip(monty_run: RunMonty):
    c = Calculator(value=5)
    result = monty_run('xs[0]', inputs={'xs': [ClassInstance(c)]})
    assert result is c


@dataclass
class Address:
    city: str


@dataclass
class Resident:
    name: str
    address: Address


class ResidentClassInstance(ClassInstance):
    """Wrapper exposing the nested `Address` through a nested wrapper."""

    def convert_value(self, /, name: str, value: Any) -> Any:
        if isinstance(value, Address):
            return ClassInstance(value, eager_attrs='all')
        return value


def test_wrapper_nested_in_eager_attrs(monty_run: RunMonty):
    """A wrapper inside another wrapper's eager attrs registers too, so the
    nested instance is readable and round-trips to the host object."""
    addr = Address(city='NYC')
    wrapper = ResidentClassInstance(Resident(name='Bob', address=addr), eager_attrs='all')
    assert monty_run('(x.name, x.address.city, repr(x))', inputs={'x': wrapper}) == snapshot(
        ('Bob', 'NYC', "Resident(name='Bob', address=Address(city='NYC'))")
    )
    assert monty_run('x.address', inputs={'x': wrapper}) is addr


# === MontyClassProxy stand-ins for sandbox-defined classes ===


def test_sandbox_class_type_round_trips(session: MontySession):
    proxy = session.feed_run('class Point:\n    pass\nPoint')
    assert session.feed_run('value is Point', inputs={'value': proxy}) is True
    assert isinstance(proxy, MontyClassTypeProxy)

    exported_type, instance = session.feed_run('Point, Point()')
    assert exported_type == proxy
    assert isinstance(instance, MontyClassProxy)
    assert instance.name == 'Point'


@pytest.mark.parametrize(
    'args',
    [
        pytest.param('Point', id='class-only'),
        pytest.param('Point()', id='instance-only'),
        pytest.param('Point, Point()', id='class-first'),
        pytest.param('Point(), Point', id='instance-first'),
    ],
)
def test_missing_function_with_sandbox_class_arguments(monty_run: RunMonty, args: str):
    with pytest.raises(MontyRuntimeError) as exc_info:
        monty_run(f'class Point:\n    pass\nmissing({args})')
    inner = exc_info.value.exception()
    assert type(inner) is NameError
    assert str(inner) == "name 'missing' is not defined"


def test_sandbox_class_returns_proxy(monty_run: RunMonty):
    code = 'class Foo:\n    def __init__(self, a: int):\n        self.a = a\nFoo(1)'
    result = monty_run(code)
    assert isinstance(result, MontyClassProxy)
    assert result.name == snapshot('Foo')
    assert result.is_dataclass is False
    assert result.attributes == snapshot({'a': 1})
    assert repr(result) == snapshot("MontyClassProxy(name='Foo', attributes={'a': 1})")


def test_proxy_round_trips_to_the_sandbox_object(session: MontySession):
    """Passing a proxy back hands the sandbox its original object, not a host copy."""
    session.feed_run('class Foo:\n    def __init__(self):\n        self.x = 1\nfoo = Foo()')
    proxy = session.feed_run('foo')
    assert isinstance(proxy, MontyClassProxy)
    assert isinstance(proxy.id, UUID)
    assert session.feed_run('(back is foo, isinstance(back, Foo), back.x)', inputs={'back': proxy}) == snapshot(
        (True, True, 1)
    )

    def echo(value: object) -> object:
        return value

    assert session.feed_run('echo(foo) is foo', external_lookup={'echo': echo}) is True


def test_proxy_of_freed_sandbox_object_is_rejected(session: MontySession):
    proxy = session.feed_run('class Foo:\n    pass\nFoo()')
    assert isinstance(proxy, MontyClassProxy)
    with pytest.raises(pydantic_monty.MontyRuntimeError) as exc_info:
        session.feed_run('x', inputs={'x': proxy})
    assert str(exc_info.value).replace(str(proxy.id), '<id>') == snapshot(
        "RuntimeError: invalid input type: sandbox instance of 'Foo' (id <id>) no longer exists"
    )


def test_proxy_round_trips_nested_and_ignores_edited_attributes(session: MontySession):
    session.feed_run('class Foo:\n    def __init__(self):\n        self.x = 1\nfoo = Foo()')
    proxy = session.feed_run('foo')
    assert isinstance(proxy, MontyClassProxy)
    proxy.attributes['x'] = 99
    code = "(items[0] is foo, mapping['k'] is foo, foo.x)"
    assert session.feed_run(code, inputs={'items': [proxy], 'mapping': {'k': proxy}}) == snapshot((True, True, 1))


def test_dataclass_proxy_round_trips(session: MontySession):
    session.feed_run('from dataclasses import dataclass\n@dataclass\nclass P:\n    x: int\n    y: int\np = P(1, 2)')
    proxy = session.feed_run('p')
    assert isinstance(proxy, MontyClassProxy)
    assert proxy.is_dataclass is True
    assert session.feed_run('(back is p, back == P(1, 2))', inputs={'back': proxy}) == snapshot((True, True))


def test_proxy_resolves_after_dump_load(pool: Monty):
    """The uuid index is rebuilt from the dump, so a proxy still names its object."""
    with pool.checkout() as session:
        session.feed_run('class Foo:\n    def __init__(self):\n        self.x = 1\nfoo = Foo()')
        proxy = session.feed_run('foo')
        blob = session.dump()

    with pool.checkout() as session:
        assert session.load_session(blob) is None
        assert session.feed_run('(back is foo, isinstance(back, Foo))', inputs={'back': proxy}) == snapshot(
            (True, True)
        )


def test_host_instance_proxy_after_restore_re_enters_as_host_copy(pool: Monty):
    """A proxy for a host object the fresh session never saw is host-origin, so
    passing it back makes a host-backed copy rather than raising."""
    p = Person(name='Alice', age=30)
    with pool.checkout() as session:
        session.feed_run('x = obj', inputs={'obj': ClassInstance(p, eager_attrs='all')})
        blob = session.dump()

    with pool.checkout() as session:
        assert session.load_session(blob) is None
        proxy = session.feed_run('x')
        assert isinstance(proxy, MontyClassProxy)
        code = '(type(y).__name__, y.name, y is x, y == x)'
        assert session.feed_run(code, inputs={'y': proxy}) == snapshot(('Person', 'Alice', False, True))


def test_sandbox_dataclass_returns_proxy(monty_run: RunMonty):
    code = 'from dataclasses import dataclass\n@dataclass\nclass P:\n    x: int\n    y: int\nP(1, 2)'
    result = monty_run(code)
    assert isinstance(result, MontyClassProxy)
    assert result.name == snapshot('P')
    assert result.is_dataclass is True
    assert result.attributes == snapshot({'x': 1, 'y': 2})


FOO_CLASS = 'class Foo:\n    def __init__(self, a):\n        self.a = a\n'
DATACLASS_IMPORT = 'from dataclasses import dataclass\n'


def test_plain_class_proxies_compare_by_identity(session: MontySession):
    """A class without `__eq__` compares by identity in the sandbox, so proxies
    of distinct objects differ even when their attributes match."""
    session.feed_run(FOO_CLASS + 'foo = Foo(1)')
    first, second = session.feed_run('foo'), session.feed_run('foo')
    a, b = session.feed_run('[Foo(1), Foo(1)]')
    assert first == second
    assert hash(first) == hash(second)
    assert a != b
    assert (a == 1, a != 1) == snapshot((False, True))


@pytest.mark.parametrize('container', ['{Foo(1), Foo(1)}', 'frozenset([Foo(1), Foo(1)])', '{Foo(1): 1, Foo(1): 2}'])
def test_containers_of_plain_class_proxies_keep_every_object(monty_run: RunMonty, container: str):
    result = monty_run(FOO_CLASS + container)
    assert len(result) == 2
    assert all(isinstance(item, MontyClassProxy) for item in result)


def test_dataclass_proxies_compare_fields(session: MontySession):
    session.feed_run(DATACLASS_IMPORT + '@dataclass\nclass P:\n    x: int\n    y: list')
    a, b, c = session.feed_run('[P(1, [2]), P(1, [2]), P(1, [3])]')
    assert a == b
    assert a != c
    with pytest.raises(TypeError) as exc_info:
        hash(a)
    assert exc_info.value.args[0] == snapshot("unhashable type: 'P'")


def test_frozen_dataclass_proxies_hash_fields(session: MontySession):
    session.feed_run(DATACLASS_IMPORT + '@dataclass(frozen=True)\nclass F:\n    x: int')
    one, other_one = session.feed_run('F(1)'), session.feed_run('F(1)')
    assert one == other_one
    assert hash(one) == hash(other_one)
    assert len({one, other_one}) == 1
    returned = session.feed_run('{F(1), F(2), F(1)}')
    assert sorted(item.attributes['x'] for item in returned) == snapshot([1, 2])


def test_dataclasses_of_different_classes_differ(session: MontySession):
    """Two classes sharing a name are different classes: the class id decides."""
    define = DATACLASS_IMPORT + '@dataclass(frozen=True)\nclass P:\n    x: int\n'
    first = session.feed_run(define + 'P(1)')
    second = session.feed_run(define + 'P(1)')
    assert first.name == second.name
    assert first != second


def test_dataclass_fields_compare_nested_proxies(session: MontySession):
    session.feed_run(FOO_CLASS + DATACLASS_IMPORT + '@dataclass\nclass P:\n    foo: Foo\nfoo = Foo(1)')
    a, b, c = session.feed_run('[P(foo), P(foo), P(Foo(1))]')
    assert a == b
    assert a != c


def test_editing_attributes_does_not_change_the_proxy(session: MontySession):
    """`attributes` is a copy, so a host edit cannot change `==` or the hash of
    a proxy already stored in a set."""
    session.feed_run(DATACLASS_IMPORT + '@dataclass(frozen=True)\nclass F:\n    x: int')
    proxy = session.feed_run('F(1)')
    members = {proxy}
    proxy.attributes['x'] = 2
    assert proxy.attributes == snapshot({'x': 1})
    assert proxy in members
    assert proxy == session.feed_run('F(1)')


def test_cyclic_dataclass_compares_placeholders(monty_run: RunMonty):
    """A back-reference crosses as the `'...'` placeholder, so two distinct
    self-referencing instances compare equal on the host where the sandbox
    raises `RecursionError`."""
    code = '@dataclass\nclass P:\n    other: object\na = P(None)\na.other = a\nb = P(None)\nb.other = b\n[a, b]'
    a, b = monty_run(DATACLASS_IMPORT + code)
    assert a.attributes == snapshot({'other': '...'})
    assert a == b


def test_nested_dataclass_proxies_compare_and_hash_fields(session: MontySession):
    session.feed_run(
        DATACLASS_IMPORT
        + '@dataclass(frozen=True)\nclass Inner:\n    v: int\n@dataclass(frozen=True)\nclass Outer:\n    inner: Inner'
    )
    a, b, c = session.feed_run('[Outer(Inner(1)), Outer(Inner(1)), Outer(Inner(2))]')
    assert a.attributes['inner'] is not b.attributes['inner']
    assert a == b
    assert hash(a) == hash(b)
    assert a != c
    assert len({a, b, c}) == 2


def test_dataclass_field_missing_from_attributes_raises(monty_run: RunMonty):
    """A body `__init__` that never sets a field leaves it unset; the generated
    `__eq__` then raises, on the host as in the sandbox."""
    code = '@dataclass\nclass P:\n    x: int\n    y: int\n    def __init__(self, x):\n        self.x = x\n[P(1), P(1)]'
    a, b = monty_run(DATACLASS_IMPORT + code)
    with pytest.raises(AttributeError) as exc_info:
        _ = a == b
    assert exc_info.value.args[0] == snapshot("'P' object has no attribute 'y'")


class Tracked:
    """A host class whose `__eq__` and `__hash__` record every call."""

    calls: list[str] = []

    def __eq__(self, other: object) -> bool:
        Tracked.calls.append('eq')
        return self is other

    def __hash__(self) -> int:
        Tracked.calls.append('hash')
        return 0


def test_dataclass_holding_host_objects_compares_by_identity(session: MontySession):
    """Replaying a generated `__eq__` or hashing the compared fields would call a
    host object's `__eq__` / `__hash__`, which the sandbox was never given, so a
    proxy reaching one, directly or through containers, compares by identity."""
    Tracked.calls.clear()
    code = (
        '@dataclass\nclass K:\n    item: object\n    def __hash__(self):\n        return 0\n'
        'k = K(a)\nkeys = {k: 1, K((b,)): 2, K([a]): 3, K({1: b}): 4}'
    )
    session.feed_run(DATACLASS_IMPORT + code, inputs={'a': ClassInstance(Tracked()), 'b': ClassInstance(Tracked())})
    keys = session.feed_run('keys')
    assert list(keys.values()) == [1, 2, 3, 4]
    # separate results, so distinct proxies of the one sandbox object
    first, second = session.feed_run('k'), session.feed_run('k')
    assert first is not second
    assert first == second
    assert hash(first) == hash(second)
    # equal fields but a distinct object: the sandbox says equal, the host does not
    distinct = session.feed_run('K(a)')
    assert first != distinct
    assert len({*keys, first, distinct}) == 5
    assert Tracked.calls == []


def test_custom_eq_proxies_compare_by_identity(session: MontySession):
    """The host cannot run a user `__eq__`, so it falls back to identity; a
    class defining `__eq__` without `__hash__` stays unhashable."""
    session.feed_run(
        'class Money:\n'
        '    def __init__(self, cents):\n'
        '        self.cents = cents\n'
        '    def __eq__(self, other):\n'
        '        return isinstance(other, Money) and self.cents == other.cents\n'
        'm = Money(5)'
    )
    first, second, distinct = session.feed_run('m'), session.feed_run('m'), session.feed_run('Money(5)')
    assert first == second
    assert first != distinct
    with pytest.raises(TypeError) as exc_info:
        hash(first)
    assert exc_info.value.args[0] == snapshot("unhashable type: 'Money'")


def test_custom_hash_proxies_hash_by_identity(session: MontySession):
    """A user `__eq__` and `__hash__` cannot run on the host, so proxies compare
    and hash by identity."""
    session.feed_run(
        'class Key:\n'
        '    def __init__(self, k):\n'
        '        self.k = k\n'
        '    def __eq__(self, other):\n'
        '        return isinstance(other, Key) and self.k == other.k\n'
        '    def __hash__(self):\n'
        '        return hash(self.k)\n'
        'key = Key(1)'
    )
    first, second, distinct = session.feed_run('key'), session.feed_run('key'), session.feed_run('Key(1)')
    assert first == second
    assert hash(first) == hash(second)
    assert first != distinct
    assert len({first, second, distinct}) == 2
    result = session.feed_run('{Key(1): "a", Key(2): "b"}')
    assert sorted(result.values()) == snapshot(['a', 'b'])


@pytest.mark.parametrize(
    'decorator,body,hashable',
    [
        pytest.param('@dataclass', '', False, id='eq'),
        pytest.param('@dataclass(frozen=True)', '', True, id='frozen_eq'),
        pytest.param('@dataclass', '    def __hash__(self):\n        return hash(self.x)\n', True, id='eq_and_hash'),
    ],
)
def test_dataclass_with_own_eq_compares_by_identity(session: MontySession, decorator: str, body: str, hashable: bool):
    """A body `__eq__` replaces the generated one, so the host falls back to
    identity even though the class is a dataclass."""
    eq = '    def __eq__(self, other):\n        return isinstance(other, P) and self.x == other.x\n'
    session.feed_run(DATACLASS_IMPORT + f'{decorator}\nclass P:\n    x: int\n{eq}{body}p = P(1)')
    first, second, distinct = session.feed_run('p'), session.feed_run('p'), session.feed_run('P(1)')
    assert first == second
    assert first != distinct
    if hashable:
        assert hash(first) == hash(second)
    else:
        with pytest.raises(TypeError) as exc_info:
            hash(first)
        assert exc_info.value.args[0] == snapshot("unhashable type: 'P'")


def test_dataclass_with_own_hash_hashes_compared_fields(session: MontySession):
    """A body `__hash__` beside a generated `__eq__` cannot run on the host;
    equal proxies still hash equal, so they work as keys."""
    session.feed_run(
        DATACLASS_IMPORT
        + '@dataclass\nclass P:\n    x: int\n    tags: list\n    def __hash__(self):\n        return hash(self.x)'
    )
    a, b = session.feed_run('P(1, ["t"])'), session.feed_run('P(1, ["t"])')
    assert a == b
    assert hash(a) == hash(b)
    assert len(session.feed_run('{P(1, ["t"]), P(2, ["t"])}')) == 2


def test_object_changed_between_results_compares_its_fields(session: MontySession):
    """Two proxies of one object are snapshots: once it changes between
    results they differ, so `==` agrees with the field hash; a proxy still
    equals itself with a NaN field, as `self is other` makes it in the sandbox."""
    session.feed_run(
        DATACLASS_IMPORT + '@dataclass\nclass P:\n    x: float\n    def __hash__(self):\n        return 0\np = P(1.0)'
    )
    before, same = session.feed_run('p'), session.feed_run('p')
    after = session.feed_run('p.x = 2.0\np')
    assert before == same
    assert before != after
    assert len({before, same, after}) == 2
    nan = session.feed_run('p.x = float("nan")\np')
    assert nan == nan


@pytest.mark.parametrize(
    'decorator,body',
    [
        pytest.param('@dataclass(frozen=True)', '', id='frozen'),
        pytest.param('@dataclass', '    def __hash__(self):\n        return 0\n', id='own_hash'),
    ],
)
def test_shared_dataclass_graph_hashes_and_compares_quickly(session: MontySession, decorator: str, body: str):
    """A shared sub-object is one proxy, so a graph with 2**60 paths hashes
    and compares in time linear in its 60 objects."""
    session.feed_run(
        DATACLASS_IMPORT
        + f'{decorator}\nclass N:\n    a: object\n    b: object\n{body}'
        + 'def chain():\n    x = None\n    for _ in range(60):\n        x = N(x, x)\n    return x'
    )
    first, second = session.feed_run('[chain(), chain()]')
    assert first == second
    assert hash(first) == hash(second)
    assert len({first, second}) == 1


def test_proxy_as_host_dict_key_round_trips(session: MontySession):
    session.feed_run(FOO_CLASS + 'foo = Foo(1)')
    proxy = session.feed_run('foo')
    mapping = {proxy: 'value'}
    assert mapping[session.feed_run('foo')] == 'value'
    assert session.feed_run('[(k is foo, v) for k, v in m.items()]', inputs={'m': mapping}) == snapshot(
        [(True, 'value')]
    )


# === Async method calls ===


async def test_async_method_call_coroutine():
    """`call_method` returning a coroutine works with AsyncMonty like async externals."""

    class AsyncGreeter:
        async def greet(self, name: str) -> str:
            return f'hi {name}'

    async with AsyncMonty() as pool:
        async with pool.checkout() as session:
            result = await session.feed_run(
                'await g.greet("sam")', inputs={'g': ClassInstance(AsyncGreeter(), allowed_methods='all')}
            )
    assert result == snapshot('hi sam')


async def test_async_method_result_passes_convert_value():
    """`convert_value` applies to the awaited result of an async method, not
    the coroutine object — a redaction hook must see the resolved value."""

    class AsyncGreeter:
        async def greet(self, name: str) -> str:
            return f'hi {name}'

    async with AsyncMonty() as pool:
        async with pool.checkout() as session:
            result = await session.feed_run(
                'await g.greet("sam")', inputs={'g': UpperClassInstance(AsyncGreeter(), allowed_methods='all')}
            )
    assert result == snapshot('HI SAM')


async def test_async_lazy_attr_host_error_raised_in_sandbox():
    async with AsyncMonty() as pool:
        async with pool.checkout() as session:
            inputs = {'v': ClassInstance(Vault(), lazy_attrs='all')}
            assert await session.feed_run(LAZY_ERROR_CODE, inputs=inputs) == snapshot("'boom'")
            with pytest.raises(pydantic_monty.MontyRuntimeError) as exc_info:
                await session.feed_run("hasattr(v, 'secret')")
            assert str(exc_info.value) == snapshot('KeyError: boom')
            code = 'try:\n    r = v.amount\nexcept TypeError as e:\n    r = str(e)\nr'
            assert await session.feed_run(code) == snapshot(
                'Cannot convert fractions.Fraction to Monty value — wrap class instances in pydantic_monty.ClassInstance(...)'
            )
            assert await session.feed_run('v.fine') == snapshot(1)


async def test_async_lazy_attr_host_error_feed_start_resume_auto():
    async with AsyncMonty() as pool:
        async with pool.checkout() as session:
            snap = await session.feed_start(LAZY_ERROR_CODE, inputs={'v': ClassInstance(Vault(), lazy_attrs='all')})
            assert isinstance(snap, AsyncNameLookupSnapshot)
            done = await snap.resume_auto()
            assert isinstance(done, MontyComplete)
            assert done.output == snapshot("'boom'")
            assert await session.feed_run('v.fine') == snapshot(1)


# === Dump / load fallback ===


def test_dump_load_into_new_session_falls_back_to_proxy(pool: Monty):
    """After restoring into a new session the instance store is empty: returned
    instances become proxies, method calls fail, lazy lookups raise AttributeError."""
    p = Person(name='Alice', age=30)
    wrapper = ClassInstance(p, eager_attrs=['name'], lazy_attrs='all', allowed_methods='all')
    with pool.checkout() as session:
        session.feed_run('x = obj', inputs={'obj': wrapper})
        blob = session.dump()

    with pool.checkout() as session:
        assert session.load_session(blob) is None
        result = session.feed_run('x')
        assert isinstance(result, MontyClassProxy)
        assert result.name == snapshot('Person')
        assert result.attributes == snapshot({'name': 'Alice'})

    with pool.checkout() as session:
        assert session.load_session(blob) is None
        with pytest.raises(pydantic_monty.MontyRuntimeError) as exc_info:
            session.feed_run('x.greeting()')
        inner = exc_info.value.exception()
        assert isinstance(inner, RuntimeError)
        # the message embeds the (unstable) host id — normalize it before comparing
        assert re.sub(r'\(id [0-9a-f-]+\)', '(id ...)', str(inner)) == snapshot(
            "no host object registered for method call 'greeting' (id ...) — the instance store is empty after loading a dump into a fresh session"
        )

    with pool.checkout() as session:
        assert session.load_session(blob) is None
        with pytest.raises(pydantic_monty.MontyRuntimeError) as attr_exc_info:
            session.feed_run('x.age')
        assert str(attr_exc_info.value) == snapshot("AttributeError: 'Person' object has no attribute 'age'")


def test_type_after_restore_is_class_type_proxy(pool: Monty):
    """`type(x)` of a restored host instance has no class object to resolve
    to; the host gets a `MontyClassTypeProxy` that re-enters as the same type."""
    p = Person(name='Alice', age=30)
    with pool.checkout() as session:
        session.feed_run('x = obj', inputs={'obj': ClassInstance(p, eager_attrs='all')})
        blob = session.dump()

    with pool.checkout() as session:
        assert session.load_session(blob) is None
        proxy = session.feed_run('type(x)')
        assert isinstance(proxy, MontyClassTypeProxy)
        assert proxy.name == snapshot('Person')
        assert proxy.is_dataclass is True
        assert isinstance(proxy.id, UUID)
        assert proxy.attributes == snapshot({})
        assert repr(proxy) == snapshot("MontyClassTypeProxy(name='Person', attributes={})")
        assert proxy == session.feed_run('type(x)')
        assert hash(proxy) == hash(session.feed_run('type(x)'))
        assert len({proxy, session.feed_run('type(x)')}) == 1
        assert proxy != session.feed_run('class Other:\n    pass\nOther')
        code = '(t is type(x), isinstance(x, t), t.__name__)'
        assert session.feed_run(code, inputs={'t': proxy}) == snapshot((True, True, 'Person'))


def test_class_type_after_restore_keeps_eager_class_attrs(pool: Monty):
    with pool.checkout() as session:
        session.feed_run('S = Shape', inputs={'Shape': ClassType(Shape, eager_attrs='all')})
        blob = session.dump()

    with pool.checkout() as session:
        assert session.load_session(blob) is None
        proxy = session.feed_run('S')
        assert isinstance(proxy, MontyClassTypeProxy)
        assert proxy.attributes == snapshot({'SIDES': 4, 'KIND': 'polygon'})
        proxy.attributes['SIDES'] = 5
        assert proxy.attributes == snapshot({'SIDES': 4, 'KIND': 'polygon'})
        assert session.feed_run('(t is S, t.SIDES)', inputs={'t': proxy}) == snapshot((True, 4))


# === ClassType instantiation ===


def test_class_type_instantiation(monty_run: RunMonty):
    result = monty_run(
        'p = Person("Sam", 4)\np.greeting()',
        inputs={
            'Person': pydantic_monty.ClassType(
                Person, init=True, instance_eager_attrs='all', instance_allowed_methods='all'
            )
        },
    )
    assert result == snapshot('hi Sam')


def test_class_type_constructed_instance_round_trips(monty_run: RunMonty):
    result = monty_run(
        'Person("Ada", 36)',
        inputs={'Person': pydantic_monty.ClassType(Person, init=True, instance_eager_attrs='all')},
    )
    assert result == Person(name='Ada', age=36)


def test_class_type_init_false_raises_in_sandbox(monty_run: RunMonty):
    with pytest.raises(pydantic_monty.MontyRuntimeError) as exc_info:
        monty_run('Person("Sam", 4)', inputs={'Person': pydantic_monty.ClassType(Person)})
    assert str(exc_info.value) == snapshot("TypeError: cannot instantiate host class 'Person'")


def test_class_type_constructor_exception_propagates(monty_run: RunMonty):
    with pytest.raises(pydantic_monty.MontyRuntimeError) as exc_info:
        monty_run(
            'Person("Sam")',
            inputs={'Person': pydantic_monty.ClassType(Person, init=True)},
        )
    assert str(exc_info.value) == snapshot("TypeError: Person.__init__() missing 1 required positional argument: 'age'")


def test_class_type_kwargs_and_instance_policy(monty_run: RunMonty):
    # kwargs reach the constructor; the constructed instance obeys the
    # wrapper's instance policy (allowed_methods here)
    result = monty_run(
        'c = Calculator(value=10)\nc.add(5)',
        inputs={'Calculator': pydantic_monty.ClassType(Calculator, init=True, instance_allowed_methods={'add'})},
    )
    assert result == snapshot(15)


def test_class_type_denied_method_on_constructed_instance(monty_run: RunMonty):
    with pytest.raises(pydantic_monty.MontyRuntimeError) as exc_info:
        monty_run(
            'Calculator(value=10).boom()',
            inputs={'Calculator': pydantic_monty.ClassType(Calculator, init=True, instance_allowed_methods={'add'})},
        )
    assert str(exc_info.value) == snapshot("AttributeError: 'Calculator' object has no attribute 'boom'")


class RedactingClassType(pydantic_monty.ClassType):
    """Class wrapper whose `convert_value` redacts one method's result."""

    def convert_value(self, /, name: str, value: Any) -> Any:
        return 'redacted' if name == 'add' else value


def test_class_type_convert_value_covers_constructed_instances(monty_run: RunMonty):
    wrapper = RedactingClassType(Calculator, init=True, instance_allowed_methods={'add', 'scale'})
    result = monty_run('c = Calculator(value=10)\n[c.add(5), c.scale()]', inputs={'Calculator': wrapper})
    assert result == snapshot(['redacted', 20])


def test_class_type_convert_value_covers_instances_sent_with_it(monty_run: RunMonty):
    wrapper = pydantic_monty.ClassInstance(
        Calculator(3), allowed_methods={'add'}, class_type=RedactingClassType(Calculator)
    )
    assert monty_run('c.add(1)', inputs={'c': wrapper}) == snapshot('redacted')


class Shape:
    """Plain class with a class constant, a classmethod, and a staticmethod."""

    SIDES = 4
    KIND = 'polygon'

    def __init__(self, size: int) -> None:
        self.size = size

    @classmethod
    def unit(cls) -> int:
        return cls.SIDES

    @staticmethod
    def double(n: int) -> int:
        return n * 2


def test_class_type_eager_class_attrs(monty_run: RunMonty):
    """eager_attrs on a ClassType sends class constants with the type."""
    wrapper = pydantic_monty.ClassType(Shape, eager_attrs='all')
    assert monty_run('Shape.SIDES + len(Shape.KIND)', inputs={'Shape': wrapper}) == snapshot(11)


def test_constructed_instance_keeps_explicit_class_id(monty_run: RunMonty):
    """`instance_wrapper` passes the ClassType itself, so a pinned `id` reaches
    the constructed instance's class branch and `type(p)` is the input class."""
    wrapper = pydantic_monty.ClassType(Person, id=uuid4(), init=True, instance_eager_attrs='all')
    code = 'p = Person("Sam", 4)\n(type(p) == Person, type(p) is Person, {type(p): 1}[Person], isinstance(p, Person))'
    assert monty_run(code, inputs={'Person': wrapper}) == snapshot((True, True, 1, True))


def test_constructed_instance_of_other_class_gets_default_class_type():
    """A constructor returning another class's instance (a `__new__` override)
    is wrapped with that class's default ClassType rather than raising."""

    class Base:
        def __new__(cls, *args: Any) -> Any:
            return object.__new__(Derived)

    class Derived(Base):
        pass

    wrapper = pydantic_monty.ClassType(Base, init=True)
    wrapped = wrapper.instance_wrapper(wrapper.value())
    assert wrapped.class_type is not wrapper
    assert wrapped.class_type is not None
    assert wrapped.class_type.value is Derived


def test_instance_class_branch_carries_eager_class_attrs(monty_run: RunMonty):
    """A ClassType's eager class attrs travel with each of its instances, so
    `type(x)` sees them without the class crossing as a value."""
    class_type = pydantic_monty.ClassType(Shape, eager_attrs=['SIDES'])
    inputs = {'x': ClassInstance(Shape(1), class_type=class_type)}
    assert monty_run('(type(x).SIDES, x.__class__.SIDES)', inputs=inputs) == snapshot((4, 4))


def test_type_of_two_instances_is_one_object(monty_run: RunMonty):
    inputs = {'a': ClassInstance(Person('A', 1)), 'b': ClassInstance(Person('B', 2))}
    assert monty_run('(type(a) is type(b), {type(a): 1}[type(b)], isinstance(a, type(b)))', inputs=inputs) == snapshot(
        (True, 1, True)
    )


def test_class_type_eager_all_skips_descriptors(monty_run: RunMonty):
    """eager_attrs='all' sends only plain class constants: non-callable
    descriptors like `functools.cached_property` are class machinery, not
    values, and must not be serialized."""

    class WithCached:
        KIND = 'cached'

        @cached_property
        def expensive(self) -> int:
            return 99

    wrapper = pydantic_monty.ClassType(WithCached, eager_attrs='all')
    assert monty_run('W.KIND', inputs={'W': wrapper}) == snapshot('cached')
    with pytest.raises(pydantic_monty.MontyRuntimeError) as exc_info:
        monty_run('W.expensive', inputs={'W': wrapper})
    assert str(exc_info.value) == snapshot("AttributeError: type object 'WithCached' has no attribute 'expensive'")


def test_class_type_lazy_class_attr(monty_run: RunMonty):
    """lazy_attrs on a ClassType serves class constants on demand."""
    wrapper = pydantic_monty.ClassType(Shape, lazy_attrs={'SIDES'})
    assert monty_run('Shape.SIDES', inputs={'Shape': wrapper}) == snapshot(4)
    with pytest.raises(pydantic_monty.MontyRuntimeError) as exc_info:
        monty_run('Shape.KIND', inputs={'Shape': wrapper})
    assert str(exc_info.value) == snapshot("AttributeError: type object 'Shape' has no attribute 'KIND'")


def test_class_type_getattr_hasattr_lazy_class_attr(monty_run: RunMonty):
    wrapper = pydantic_monty.ClassType(Shape, lazy_attrs={'SIDES'})
    code = "(hasattr(Shape, 'SIDES'), getattr(Shape, 'SIDES'), hasattr(Shape, 'KIND'), getattr(Shape, 'KIND', None))"
    assert monty_run(code, inputs={'Shape': wrapper}) == snapshot((True, 4, False, None))
    with pytest.raises(pydantic_monty.MontyRuntimeError) as exc_info:
        monty_run("getattr(Shape, 'KIND')", inputs={'Shape': wrapper})
    assert str(exc_info.value) == snapshot("AttributeError: type object 'Shape' has no attribute 'KIND'")


def test_class_type_classmethod_call(monty_run: RunMonty):
    wrapper = pydantic_monty.ClassType(Shape, allowed_methods={'unit', 'double'})
    assert monty_run('Shape.unit()', inputs={'Shape': wrapper}) == snapshot(4)
    assert monty_run('Shape.double(21)', inputs={'Shape': wrapper}) == snapshot(42)


def test_class_type_denied_classmethod(monty_run: RunMonty):
    with pytest.raises(pydantic_monty.MontyRuntimeError) as exc_info:
        monty_run('Shape.unit()', inputs={'Shape': pydantic_monty.ClassType(Shape)})
    assert str(exc_info.value) == snapshot("AttributeError: type object 'Shape' has no attribute 'unit'")


def test_class_type_all_serves_classmethod_and_staticmethod(monty_run: RunMonty):
    wrapper = ClassType(Shape, allowed_methods='all')
    assert monty_run('(Shape.unit(), Shape.double(21))', inputs={'Shape': wrapper}) == snapshot((4, 42))


class ShadowingMeta(type):
    """Metaclass whose data descriptor hides the classmethod of the same name."""

    @property
    def unit(cls) -> Any:
        return stored_callable


class MetaShape(Shape, metaclass=ShadowingMeta):
    pass


def test_class_type_all_calls_the_classmethod_not_a_metaclass_attribute(monty_run: RunMonty):
    """'all' binds the classmethod found on the class; an explicit set calls what `getattr` returns."""
    wrapper = ClassType(MetaShape, allowed_methods='all')
    assert monty_run('(MetaShape.unit(), MetaShape.double(21))', inputs={'MetaShape': wrapper}) == snapshot((4, 42))
    wrapper = ClassType(MetaShape, allowed_methods={'unit'})
    assert monty_run('MetaShape.unit()', inputs={'MetaShape': wrapper}) == snapshot('stored callable')


class DenyUnitClassType(ClassType):
    """Class wrapper whose `get_attr` refuses `unit`."""

    def get_attr(self, name: str, policy: Any) -> Any:
        if name == 'unit':
            raise self.attr_error(name)
        return super().get_attr(name, policy)


class DenyUnitGate(ClassType):
    """Class wrapper refusing `unit` through `method_allowed`."""

    def method_allowed(self, name: str) -> bool:
        return name != 'unit'


def test_class_type_get_attr_override_gates_explicit_set(monty_run: RunMonty):
    wrapper = DenyUnitClassType(Shape, allowed_methods={'unit', 'double'})
    assert monty_run('Shape.double(21)', inputs={'Shape': wrapper}) == snapshot(42)
    with pytest.raises(pydantic_monty.MontyRuntimeError) as exc_info:
        monty_run('Shape.unit()', inputs={'Shape': wrapper})
    assert str(exc_info.value) == snapshot("AttributeError: type object 'Shape' has no attribute 'unit'")


@pytest.mark.parametrize('allowed_methods', ['all', {'unit', 'double'}])
def test_class_type_method_allowed_override_denies(monty_run: RunMonty, allowed_methods: Any):
    wrapper = DenyUnitGate(Shape, allowed_methods=allowed_methods)
    assert monty_run('Shape.double(21)', inputs={'Shape': wrapper}) == snapshot(42)
    with pytest.raises(pydantic_monty.MontyRuntimeError) as exc_info:
        monty_run('Shape.unit()', inputs={'Shape': wrapper})
    assert str(exc_info.value) == snapshot("AttributeError: type object 'Shape' has no attribute 'unit'")


def test_class_type_explicit_set_denies_unlisted_classmethod(monty_run: RunMonty):
    with pytest.raises(pydantic_monty.MontyRuntimeError) as exc_info:
        monty_run('Shape.unit()', inputs={'Shape': ClassType(Shape, allowed_methods={'double'})})
    assert str(exc_info.value) == snapshot("AttributeError: type object 'Shape' has no attribute 'unit'")


@pytest.mark.parametrize('allowed_methods', ['all', {'greeting'}])
def test_class_type_denies_instance_method(monty_run: RunMonty, allowed_methods: Any):
    """An instance method reached through the class would take an arbitrary
    sandbox value as `self`, so only classmethods/staticmethods are served —
    even when the host named the method explicitly."""
    inputs = {
        'Person': ClassType(Person, allowed_methods=allowed_methods),
        'other': ClassInstance(Person(name='Bob', age=1)),
    }
    with pytest.raises(pydantic_monty.MontyRuntimeError) as exc_info:
        monty_run('Person.greeting(other)', inputs=inputs)
    assert str(exc_info.value) == snapshot("AttributeError: type object 'Person' has no attribute 'greeting'")


def test_type_of_instance_call_denied_without_init(monty_run: RunMonty):
    """Every ClassInstance materializes a default ClassType for its class, so
    calling type(x) is denied by that wrapper's init=False policy — not a
    store miss."""
    p = Person(name='Alice', age=30)
    with pytest.raises(pydantic_monty.MontyRuntimeError) as exc_info:
        monty_run('type(x)("Bob", 2)', inputs={'x': ClassInstance(p)})
    assert str(exc_info.value) == snapshot("TypeError: cannot instantiate host class 'Person'")


def test_type_of_host_instance_round_trips_to_class(monty_run: RunMonty):
    # type(x) of a host instance crosses back and resolves to the real class
    p = Person(name='Alice', age=30)
    result = monty_run('type(x)', inputs={'x': ClassInstance(p)})
    assert result is Person


def test_instance_uuid_is_stable_across_feeds(session: MontySession):
    # the same host object keeps one identity for the whole session, so two
    # sends compare equal (each send still allocates its own sandbox proxy,
    # so `a is b` stays False — see limitations/classes.md)
    p = Person(name='Alice', age=30)
    wrapper = ClassInstance(p, eager_attrs='all')
    session.feed_run('a = x', inputs={'x': wrapper})
    result = session.feed_run('a == b', inputs={'b': wrapper})
    assert result is True


# === Wrapper identity ids ===


def test_duplicate_wrapper_id_rejected(monty_run: RunMonty):
    """Two wrappers sharing an id but wrapping different objects would alias
    routing (calls dispatch to whichever registered last) — rejected."""
    shared = uuid4()
    a = ClassInstance(Person(name='A', age=1), id=shared)
    b = ClassInstance(Person(name='B', age=2), id=shared)
    with pytest.raises(pydantic_monty.MontyRuntimeError) as exc_info:
        monty_run('[x, y]', inputs={'x': a, 'y': b})
    assert (
        str(exc_info.value) == f'ValueError: wrapper id {shared} already identifies a different object in this session'
    )


def test_class_type_duplicate_id_rejected(monty_run: RunMonty):
    shared = uuid4()
    with pytest.raises(pydantic_monty.MontyRuntimeError) as exc_info:
        monty_run(
            '1',
            inputs={
                'A': pydantic_monty.ClassType(Person, id=shared),
                'B': pydantic_monty.ClassType(Greeter, id=shared),
            },
        )
    assert (
        str(exc_info.value) == f'ValueError: wrapper id {shared} already identifies a different object in this session'
    )


def test_unhashable_metaclass_class(monty_run: RunMonty):
    """Class identity in the store is `is`-based: a metaclass defining
    `__eq__` (which makes the class object unhashable) is never consulted."""

    class Meta(type):
        def __eq__(self, other: object) -> bool:
            return False

    class Odd(metaclass=Meta):
        def __init__(self) -> None:
            self.x = 5

    with pytest.raises(TypeError):
        hash(Odd)  # precondition: the metaclass made the class unhashable
    assert monty_run('o.x', inputs={'o': ClassInstance(Odd(), eager_attrs='all')}) == snapshot(5)


def test_equal_comparing_metaclass_classes_stay_distinct(monty_run: RunMonty):
    """Two distinct classes whose metaclass `__eq__` says they are equal must
    not share an id: the store keys by wrapper uuid and compares by `is`."""

    class Meta(type):
        def __eq__(self, other: object) -> bool:
            return True

        def __hash__(self) -> int:
            return 0

    class A(metaclass=Meta):
        def __init__(self) -> None:
            self.x = 1

    class B(metaclass=Meta):
        def __init__(self) -> None:
            self.x = 1

    assert A == B  # precondition: the metaclass makes the classes compare equal
    inputs = {'a': ClassInstance(A(), eager_attrs='all'), 'b': ClassInstance(B(), eager_attrs='all')}
    assert monty_run('(type(a) == type(b), a == b, type(a).__name__, type(b).__name__)', inputs=inputs) == snapshot(
        (False, False, 'A', 'B')
    )


def test_same_qualname_distinct_classes(monty_run: RunMonty):
    """Class ids default from `module.qualname`, so two class objects sharing a
    name get one id; one session rejects the second rather than aliasing, and
    an explicit `id` on either wrapper separates them."""

    def make_class() -> type[Any]:
        class Shadow:
            def __init__(self) -> None:
                self.x = 1

        return Shadow

    first, second = make_class(), make_class()
    assert first is not second and first.__qualname__ == second.__qualname__
    with pytest.raises(pydantic_monty.MontyRuntimeError) as exc_info:
        monty_run(
            '1',
            inputs={'a': ClassInstance(first(), eager_attrs='all'), 'b': ClassInstance(second(), eager_attrs='all')},
        )
    assert re.fullmatch(
        r'ValueError: wrapper id [0-9a-f-]{36} already identifies a different object in this session',
        str(exc_info.value),
    )
    inputs = {
        'a': ClassInstance(first(), eager_attrs='all'),
        'b': ClassInstance(second(), eager_attrs='all', class_type=pydantic_monty.ClassType(second, id=uuid4())),
    }
    assert monty_run('(type(a) == type(b), a == b)', inputs=inputs) == snapshot((False, False))


@dataclass
class Typed:
    name: str
    tags: list[str]
    parent: Typed | None = None


def test_class_type_hints(monty_run: RunMonty):
    code = 'from typing import get_type_hints\nget_type_hints(T)'
    # builtin types cross as themselves, anything else as text
    assert monty_run(code, inputs={'T': ClassType(Typed)}) == snapshot(
        {'name': str, 'tags': 'list[str]', 'parent': 'test_class_instance.Typed | None'}
    )


def test_class_type_hints_read_only_when_asked(monty_run: RunMonty):
    calls: list[str] = []

    class Counting(ClassType):
        def get_type_hints(self) -> Mapping[str, Any]:
            calls.append('get_type_hints')
            return super().get_type_hints()

    T = Counting(Typed)
    assert monty_run('T.__name__', inputs={'T': T}) == snapshot('Typed')
    assert calls == snapshot([])
    code = 'from typing import get_type_hints\nget_type_hints(T)["name"]'
    assert monty_run(code, inputs={'T': T}) is str
    assert calls == snapshot(['get_type_hints'])


def test_class_type_hints_latest_wrapper_wins(monty_run: RunMonty):
    # wrappers sharing an id are one sandbox class: the last one sent answers for its hints
    class Renamed(ClassType):
        def get_type_hints(self) -> dict[str, Any]:
            return {'renamed': int}

    class_id = uuid4()
    code = 'from typing import get_type_hints\n(a is b, get_type_hints(b))'
    inputs = {'a': ClassType(Typed, id=class_id), 'b': Renamed(Typed, id=class_id)}
    assert monty_run(code, inputs=inputs) == snapshot((True, {'renamed': int}))


def test_class_type_hints_of_an_instance_id(monty_run: RunMonty):
    # an instance wrapper of the class object, sent last, takes over the class's id
    class_id = uuid4()
    code = 'from typing import get_type_hints\nget_type_hints(T)'
    inputs = {'T': ClassType(Typed, id=class_id), 'i': ClassInstance(Typed, id=class_id)}
    assert monty_run(code, inputs=inputs) == snapshot({})


def test_class_type_hints_any_mapping(monty_run: RunMonty):
    class Proxied(ClassType):
        def get_type_hints(self) -> Mapping[str, Any]:
            return MappingProxyType({'name': str, 'count': int})

    code = 'from typing import get_type_hints\nget_type_hints(T)'
    assert monty_run(code, inputs={'T': Proxied(Typed)}) == snapshot({'name': str, 'count': int})


def test_class_type_hints_not_a_mapping(monty_run: RunMonty):
    class Broken(ClassType):
        def get_type_hints(self) -> Mapping[str, Any]:
            return [('name', str)]  # pyright: ignore[reportReturnType]

    code = """
from typing import get_type_hints
try:
    get_type_hints(T)
except TypeError as e:
    result = str(e)
result
"""
    assert monty_run(code, inputs={'T': Broken(Typed)}) == snapshot(
        'ClassType.get_type_hints() must return a mapping, not list'
    )


@pytest.mark.skipif(sys.version_info < (3, 14), reason='earlier versions evaluate annotations at class creation')
def test_class_hints_unresolvable_at_runtime(monty_run: RunMonty):
    # without `from __future__ import annotations`, a name imported only for type
    # checkers makes evaluating the hints raise, which the sandbox sees
    ns: dict[str, Any] = {}
    source = 'from dataclasses import dataclass\n@dataclass\nclass Price:\n    amount: Decimal\n    currency: str'
    # `dont_inherit` drops this module's `from __future__ import annotations`
    exec(compile(source, '<price>', 'exec', dont_inherit=True), ns)
    x = ClassInstance(ns['Price'](1, 'USD'), eager_attrs='all')
    code = """
from typing import get_type_hints
try:
    get_type_hints(type(x))
except NameError as e:
    result = (x.currency, str(e))
result
"""
    assert monty_run(code, inputs={'x': x}) == snapshot(('USD', "name 'Decimal' is not defined"))


def test_deep_proxy_chain_hash_raises_recursion_error(monty_run: RunMonty):
    """CPython's `hash()` has no recursion guard, so a long chain of proxies
    hashed through their fields would overflow the host's stack; a sandbox
    `__hash__` that never recursed lets the sandbox build such a key."""
    code = (
        '@dataclass\nclass N:\n    nxt: object\n    def __hash__(self):\n        return 1\n'
        'nodes = [N(None)]\nfor _ in range(5000):\n    nodes.append(N(nodes[-1]))\n'
        '(nodes, {nodes[-1]: 0})'
    )
    with pytest.raises(MontyRuntimeError) as exc_info:
        monty_run(DATACLASS_IMPORT + code)
    assert repr(exc_info.value) == snapshot(
        'MontyRuntimeError(RecursionError: cannot convert the result to a Python value: maximum recursion depth exceeded while hashing a dict or set key)'
    )


def test_deep_proxy_chain_hashes_from_the_leaf_up(monty_run: RunMonty):
    """A depth error is not cached, so hashing a deep chain bottom-up works."""
    code = (
        '@dataclass\nclass N:\n    nxt: object\n    def __hash__(self):\n        return 1\n'
        'nodes = [N(None)]\nfor _ in range(5000):\n    nodes.append(N(nodes[-1]))\nnodes'
    )
    nodes = monty_run(DATACLASS_IMPORT + code)
    with pytest.raises(RecursionError) as exc_info:
        hash(nodes[-1])
    assert exc_info.value.args[0] == snapshot('maximum recursion depth exceeded while hashing a MontyClassProxy')
    for node in nodes:
        hash(node)
    assert hash(nodes[-1]) == hash(nodes[-1])


def test_hash_errors_keep_no_message_per_instance(monty_run: RunMonty):
    """Proxies cache an unhashable error, whose message is built once per class,
    so a long sandbox class name is not copied once per instance. A missing
    field's error names the field, so it is built per raise and not cached."""
    code = (
        "U = dataclass(type('U' * 1000, (), {}))\n"
        '@dataclass\nclass P:\n    x: int\n    y: int\n    def __init__(self, x):\n        self.x = x\n'
        '    def __hash__(self):\n        return 0\n'
        '[U(), U(), P(1), P(2)]'
    )
    first_u, second_u, first_p, second_p = monty_run(DATACLASS_IMPORT + code)
    messages: list[object] = []
    for proxy in (first_u, second_u, first_p, second_p):
        with pytest.raises((TypeError, AttributeError)) as exc_info:
            hash(proxy)
        messages.append(exc_info.value.args[0])
    assert messages[0] == f'unhashable type: {"U" * 1000!r}'
    assert messages[0] is messages[1]
    assert messages[2] == snapshot("'P' object has no attribute 'y'")
    with pytest.raises(AttributeError) as exc_info:
        hash(first_p)
    assert exc_info.value.args[0] == messages[2]
    assert exc_info.value.args[0] is not messages[2]
