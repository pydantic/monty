from __future__ import annotations

import collections
import copy
import datetime
import gc
import itertools
import json
import pathlib
import pickle
import re
import tracemalloc
import types
import zoneinfo
from collections.abc import Callable
from typing import Any, NamedTuple

import pytest
from conftest import RunMonty
from inline_snapshot import snapshot

from pydantic_monty import (
    AsyncMonty,
    MontyComplete,
    MontyConversionError,
    MontyNamedTuple,
    MontyRuntimeError,
    MontySession,
    MontyStdTypeProxy,
)


def test_none_input(monty_run: RunMonty):
    assert monty_run('x is None', inputs={'x': None}) is True


def test_none_output(monty_run: RunMonty):
    assert monty_run('None') is None


def test_bool_true(monty_run: RunMonty):
    result = monty_run('x', inputs={'x': True})
    assert result is True
    assert type(result) is bool


def test_bool_false(monty_run: RunMonty):
    result = monty_run('x', inputs={'x': False})
    assert result is False
    assert type(result) is bool


def test_int(monty_run: RunMonty):
    assert monty_run('x', inputs={'x': 42}) == snapshot(42)
    assert monty_run('x', inputs={'x': -100}) == snapshot(-100)
    assert monty_run('x', inputs={'x': 0}) == snapshot(0)


def test_float(monty_run: RunMonty):
    assert monty_run('x', inputs={'x': 3.14}) == snapshot(3.14)
    assert monty_run('x', inputs={'x': -2.5}) == snapshot(-2.5)
    assert monty_run('x', inputs={'x': 0.0}) == snapshot(0.0)


def test_string(monty_run: RunMonty):
    assert monty_run('x', inputs={'x': 'hello'}) == snapshot('hello')
    assert monty_run('x', inputs={'x': ''}) == snapshot('')
    assert monty_run('x', inputs={'x': 'unicode: éè'}) == snapshot('unicode: éè')


def test_bytes(monty_run: RunMonty):
    assert monty_run('x', inputs={'x': b'hello'}) == snapshot(b'hello')
    assert monty_run('x', inputs={'x': b''}) == snapshot(b'')
    assert monty_run('x', inputs={'x': b'\x00\x01\x02'}) == snapshot(b'\x00\x01\x02')


def test_list(monty_run: RunMonty):
    assert monty_run('x', inputs={'x': [1, 2, 3]}) == snapshot([1, 2, 3])
    assert monty_run('x', inputs={'x': []}) == snapshot([])
    assert monty_run('x', inputs={'x': ['a', 'b']}) == snapshot(['a', 'b'])


def test_tuple(monty_run: RunMonty):
    assert monty_run('x', inputs={'x': (1, 2, 3)}) == snapshot((1, 2, 3))
    assert monty_run('x', inputs={'x': ()}) == snapshot(())
    assert monty_run('x', inputs={'x': ('a',)}) == snapshot(('a',))


def test_dict(monty_run: RunMonty):
    assert monty_run('x', inputs={'x': {'a': 1, 'b': 2}}) == snapshot({'a': 1, 'b': 2})
    assert monty_run('x', inputs={'x': {}}) == snapshot({})


def test_set(monty_run: RunMonty):
    assert monty_run('x', inputs={'x': {1, 2, 3}}) == snapshot({1, 2, 3})
    assert monty_run('x', inputs={'x': set()}) == snapshot(set())


def test_frozenset(monty_run: RunMonty):
    assert monty_run('x', inputs={'x': frozenset([1, 2, 3])}) == snapshot(frozenset({1, 2, 3}))
    assert monty_run('x', inputs={'x': frozenset()}) == snapshot(frozenset())


def test_ellipsis_input(monty_run: RunMonty):
    assert monty_run('x is ...', inputs={'x': ...}) is True


def test_ellipsis_output(monty_run: RunMonty):
    assert monty_run('...') is ...


def test_nested_list(monty_run: RunMonty):
    nested = [[1, 2], [3, [4, 5]]]
    assert monty_run('x', inputs={'x': nested}) == snapshot([[1, 2], [3, [4, 5]]])


def test_nested_dict(monty_run: RunMonty):
    nested = {'a': {'b': {'c': 1}}}
    assert monty_run('x', inputs={'x': nested}) == snapshot({'a': {'b': {'c': 1}}})


def test_mixed_nested(monty_run: RunMonty):
    mixed = {'list': [1, 2], 'tuple': (3, 4), 'nested': {'set': {5, 6}}}
    result = monty_run('x', inputs={'x': mixed})
    assert result['list'] == snapshot([1, 2])
    assert result['tuple'] == snapshot((3, 4))
    assert result['nested']['set'] == snapshot({5, 6})


def test_list_output(monty_run: RunMonty):
    assert monty_run('[1, 2, 3]') == snapshot([1, 2, 3])


def test_dict_output(monty_run: RunMonty):
    assert monty_run("{'a': 1, 'b': 2}") == snapshot({'a': 1, 'b': 2})


def test_tuple_output(monty_run: RunMonty):
    assert monty_run('(1, 2, 3)') == snapshot((1, 2, 3))


def test_set_output(monty_run: RunMonty):
    assert monty_run('{1, 2, 3}') == snapshot({1, 2, 3})


def test_builtin_function_output(monty_run: RunMonty):
    """A builtin function reaching the host is a `MontyStdTypeProxy` carrying its
    name, never the host's own callable, and crosses back in as the builtin."""
    proxy = monty_run('open')
    assert isinstance(proxy, MontyStdTypeProxy)
    assert (proxy.kind, proxy.name) == snapshot(('function', 'open'))
    assert repr(proxy) == snapshot("MontyStdTypeProxy(kind='function', name='open')")
    assert not callable(proxy)
    assert [p.name for p in monty_run('[getattr, exec, object.__setattr__]')] == snapshot(
        ['getattr', 'exec', 'object.__setattr__']
    )
    assert monty_run('x is open', inputs={'x': proxy}) is True
    assert monty_run('x', inputs={'x': proxy}) == proxy
    assert {proxy, monty_run('open')} == {proxy}

    def check(f: object) -> bool:
        return isinstance(f, MontyStdTypeProxy) and f.name == 'len'

    assert monty_run('check(len)', external_lookup={'check': check}) is True


def test_type_object_output(monty_run: RunMonty):
    """A type object returned from the sandbox reconstructs as the matching host
    class; modeled stdlib types resolve from their real module (`Path` → `PurePosixPath`)."""
    code = """
import datetime, re
from pathlib import Path
from collections import deque
[
    int, str, complex, type, object, type(None), type(...), type(NotImplemented),
    type(Path('/x')), Path,
    datetime.datetime, datetime.date, datetime.time, datetime.timedelta, datetime.timezone,
    type(re.compile('a')), type(re.match('a', 'a')),
    type(deque()),
]
"""
    # Type objects have no `__eq__` override, so `==` compares them by identity.
    assert monty_run(code) == [
        int,
        str,
        complex,
        type,
        object,
        type(None),
        type(...),
        type(NotImplemented),
        pathlib.PurePosixPath,
        pathlib.PurePosixPath,
        datetime.datetime,
        datetime.date,
        datetime.time,
        datetime.timedelta,
        datetime.timezone,
        re.Pattern,
        re.Match,
        collections.deque,
    ]


def test_type_object_input_roundtrip(monty_run: RunMonty):
    """A type object passed in as an input is preserved as a type (not degraded to
    a callable) and round-trips back out by identity."""
    type_objects: list[type[object]] = [
        int,
        str,
        type,
        object,
        bool,
        type(None),
        type(...),
        type(NotImplemented),
        datetime.datetime,
        datetime.date,
        datetime.time,
        datetime.timedelta,
        datetime.timezone,
        pathlib.PurePosixPath,
        pathlib.PurePath,
        pathlib.PosixPath,
        re.Pattern,
        re.Match,
        collections.deque,
        types.GenericAlias,
        ValueError,
        json.JSONDecodeError,
    ]
    for ty in type_objects:
        # The pathlib family all collapses to a single Monty path type, which
        # re-emerges as PurePosixPath; everything else round-trips by identity.
        expected: type[object] = pathlib.PurePosixPath if issubclass(ty, pathlib.PurePath) else ty
        assert monty_run('x', inputs={'x': ty}) is expected
    # The type of `int | None`: `types.UnionType` on every host, which is
    # `typing.Union` itself from 3.14 (and a `_SpecialForm` before it).
    assert monty_run('x', inputs={'x': types.UnionType}) is types.UnionType
    # an exception class passed in is usable as one
    assert monty_run('isinstance(ValueError(), x)', inputs={'x': ValueError}) is True


# Type objects outside the data-type allowlist, with the name each crosses out as.
PROXIED_TYPES: list[tuple[str, str]] = [
    ('type(print)', 'builtin_function_or_method'),
    ('type(lambda: 0)', 'function'),
    ('type({}.keys())', 'dict_keys'),
    ('type(iter([]))', 'list_iterator'),
    ('type(iter(lambda: 0, 0))', 'callable_iterator'),
    ('type(map(abs, []))', 'map'),
    ('type(filter(None, []))', 'filter'),
    ('type(itertools.chain([1]))', 'itertools.chain'),
    ('functools.partial', 'functools.partial'),
    ('type(sys.version_info)', 'namedtuple'),
]


@pytest.mark.parametrize(('expression', 'name'), PROXIED_TYPES, ids=[name for _, name in PROXIED_TYPES])
def test_type_object_proxy_output(monty_run: RunMonty, expression: str, name: str):
    """A type object outside the allowlist crosses out as a `MontyStdTypeProxy`
    naming the type, never the host class, and re-enters as the sandbox type."""
    proxy = monty_run(f'import functools, itertools, sys\n{expression}')
    assert isinstance(proxy, MontyStdTypeProxy)
    assert (proxy.kind, proxy.name) == ('type', name)
    assert monty_run(f'import functools, itertools, sys\nx is {expression}', inputs={'x': proxy}) is True


def test_proxied_type_input_becomes_callable(monty_run: RunMonty):
    """A host class outside the allowlist is not modelled, so like any other
    unmodelled class it enters as a host function."""
    assert monty_run('(type(x).__name__, repr(x))', inputs={'x': itertools.chain}) == snapshot(
        ('function', "<function 'chain' external>")
    )


def test_generic_alias_crosses_as_repr(monty_run: RunMonty):
    """A `list[int]` built in the sandbox has no host counterpart that could be
    rebuilt faithfully, so it crosses as its repr, while its type object is the
    host's `types.GenericAlias` and its `__args__` are real type objects."""
    assert monty_run('list[int]') == snapshot('list[int]')
    assert monty_run('type(dict[str, int])') is types.GenericAlias
    # A plain comparison: inline-snapshot reads `...` inside `snapshot()` as its placeholder.
    assert monty_run('tuple[int, str, ...].__args__') == (int, str, ...)


def test_union_crosses_as_repr(monty_run: RunMonty):
    """`int | None` built in the sandbox crosses as its repr, its type object is
    the host's `types.UnionType` (`typing.Union` itself from 3.14), and its
    `__args__` are real type objects."""
    assert monty_run('int | None') == snapshot('int | None')
    assert monty_run('type(int | None)') is types.UnionType
    assert monty_run('(int | None).__args__') == (int, type(None))


def test_generic_alias_input_becomes_callable(monty_run: RunMonty):
    """A host-built `list[int]` has no `MontyObject` form; being callable, it
    degrades to an external function the way an unmodeled class does."""
    assert monty_run('(type(x).__name__, repr(x))', inputs={'x': list[int]}) == snapshot(
        ('function', "<function 'list' external>")
    )


def test_union_input_is_rejected(monty_run: RunMonty):
    """A host-built `int | None` is not even callable, so it has no boundary form.
    The message names the host's union type, which differs before 3.14."""
    with pytest.raises(MontyConversionError) as exc_info:
        monty_run('x', inputs={'x': int | None})
    union_type = f'{types.UnionType.__module__}.{types.UnionType.__qualname__}'
    assert str(exc_info.value) == (
        f'Cannot convert {union_type} to Monty value — wrap class instances in pydantic_monty.ClassInstance(...)'
    )


def test_type_object_input_isinstance(monty_run: RunMonty):
    """A type object passed in is usable as the second argument to `isinstance`
    inside the sandbox."""
    assert monty_run('(isinstance(5, t), isinstance("a", t))', inputs={'t': int}) == snapshot((True, False))


def test_unmodeled_class_input_becomes_callable(monty_run: RunMonty):
    """A host class Monty has no `Type` for still degrades to a callable
    function at the boundary (unchanged behavior)."""

    class Foo:
        pass

    assert monty_run('(type(x).__name__, repr(x))', inputs={'x': Foo}) == snapshot(
        ('function', "<function 'Foo' external>")
    )


def test_spoofed_builtin_type_not_recognized(monty_run: RunMonty):
    """Type detection is by identity, not name/module strings: a class that
    forges `__name__`/`__module__` to impersonate `int` is not treated as the
    builtin and degrades to a callable."""

    class FakeInt:
        pass

    FakeInt.__name__ = 'int'
    FakeInt.__qualname__ = 'int'
    FakeInt.__module__ = 'builtins'

    assert monty_run('type(x).__name__', inputs={'x': FakeInt}) == snapshot('function')


def test_complex_output(monty_run: RunMonty):
    result = monty_run('[1j, (1.5 - 2j) * 2, complex(float("nan"), float("-inf"))]')
    assert [(type(z).__name__, repr(z)) for z in result] == snapshot(
        [('complex', '1j'), ('complex', '(3-4j)'), ('complex', '(nan-infj)')]
    )


def test_complex_input_roundtrip(monty_run: RunMonty):
    result = monty_run('x * 2', inputs={'x': complex(1.5, -2)})
    assert (type(result).__name__, repr(result)) == snapshot(('complex', '(3-4j)'))


def test_complex_negative_zero_roundtrip(monty_run: RunMonty):
    result = monty_run('[x, complex(-0.0, -0.0)]', inputs={'x': complex(-0.0, -0.0)})
    assert [repr(z) for z in result] == snapshot(['(-0-0j)', '(-0-0j)'])


def test_date_input_roundtrip(monty_run: RunMonty):
    result = monty_run('x', inputs={'x': datetime.date(2024, 1, 15)})
    assert (type(result).__name__, repr(result)) == snapshot(('date', 'datetime.date(2024, 1, 15)'))


def test_datetime_input_roundtrip(monty_run: RunMonty):
    result = monty_run('x', inputs={'x': datetime.datetime(2024, 1, 15, 10, 30, 5, 123456)})
    assert (type(result).__name__, repr(result)) == snapshot(
        ('datetime', 'datetime.datetime(2024, 1, 15, 10, 30, 5, 123456)')
    )


def test_aware_datetime_input_roundtrip(monty_run: RunMonty):
    result = monty_run(
        'x', inputs={'x': datetime.datetime(2024, 1, 15, 10, 30, 5, 123456, tzinfo=datetime.timezone.utc)}
    )
    assert (type(result).__name__, repr(result)) == snapshot(
        ('datetime', 'datetime.datetime(2024, 1, 15, 10, 30, 5, 123456, tzinfo=datetime.timezone.utc)')
    )


def test_time_input_roundtrip(monty_run: RunMonty):
    result = monty_run('x', inputs={'x': datetime.time(10, 30, 5, 123456)})
    assert (type(result).__name__, repr(result)) == snapshot(('time', 'datetime.time(10, 30, 5, 123456)'))


def test_aware_time_input_roundtrip(monty_run: RunMonty):
    result = monty_run('x', inputs={'x': datetime.time(10, 30, tzinfo=datetime.timezone.utc)})
    assert (type(result).__name__, repr(result)) == snapshot(
        ('time', 'datetime.time(10, 30, tzinfo=datetime.timezone.utc)')
    )


def test_named_tz_time_input_roundtrip(monty_run: RunMonty):
    tz = datetime.timezone(datetime.timedelta(hours=2), 'PLUS2')
    result = monty_run('x', inputs={'x': datetime.time(1, 2, tzinfo=tz)})
    assert (type(result).__name__, repr(result)) == snapshot(
        ('time', "datetime.time(1, 2, tzinfo=datetime.timezone(datetime.timedelta(seconds=7200), 'PLUS2'))")
    )


def test_time_fold_survives_roundtrip(monty_run: RunMonty):
    """`fold` is carried across the boundary rather than silently reset to 0."""
    result = monty_run('x', inputs={'x': datetime.time(1, 2, fold=1)})
    assert (repr(result), result.fold) == snapshot(('datetime.time(1, 2, fold=1)', 1))


def test_time_output_from_sandbox(monty_run: RunMonty):
    """A `time` built inside the sandbox comes back as a real `datetime.time`."""
    result = monty_run('import datetime\ndatetime.time(23, 59, 59, 999999)')
    assert (type(result).__name__, repr(result)) == snapshot(('time', 'datetime.time(23, 59, 59, 999999)'))


def test_aware_time_output_from_sandbox(monty_run: RunMonty):
    code = 'import datetime\ndatetime.time(6, 7, tzinfo=datetime.timezone(datetime.timedelta(hours=-5)))'
    result = monty_run(code)
    assert (type(result).__name__, repr(result)) == snapshot(
        ('time', 'datetime.time(6, 7, tzinfo=datetime.timezone(datetime.timedelta(days=-1, seconds=68400)))')
    )


def test_time_in_container_roundtrip(monty_run: RunMonty):
    """Nested `time` values convert like any other temporal type."""
    result = monty_run('x', inputs={'x': {'t': [datetime.time(1, 2)]}})
    assert result == snapshot({'t': [datetime.time(1, 2)]})


def test_timedelta_input_roundtrip(monty_run: RunMonty):
    result = monty_run('x', inputs={'x': datetime.timedelta(days=-1, seconds=3661, microseconds=42)})
    assert (type(result).__name__, repr(result)) == snapshot(
        ('timedelta', 'datetime.timedelta(days=-1, seconds=3661, microseconds=42)')
    )


def test_timezone_input_roundtrip(monty_run: RunMonty):
    result = monty_run('x', inputs={'x': datetime.timezone(datetime.timedelta(hours=2))})
    assert (type(result).__name__, repr(result)) == snapshot(
        ('timezone', 'datetime.timezone(datetime.timedelta(seconds=7200))')
    )


def test_named_timezone_input_roundtrip(monty_run: RunMonty):
    result = monty_run('x', inputs={'x': datetime.timezone(datetime.timedelta(hours=2), 'PLUS2')})
    assert (type(result).__name__, repr(result)) == snapshot(
        ('timezone', "datetime.timezone(datetime.timedelta(seconds=7200), 'PLUS2')")
    )


# === Exception types ===


def test_exception_input(monty_run: RunMonty):
    exc = ValueError('test error')
    result = monty_run('x', inputs={'x': exc})
    assert isinstance(result, ValueError)
    assert str(result) == snapshot('test error')


def test_exception_output(monty_run: RunMonty):
    result = monty_run('ValueError("created")')
    assert isinstance(result, ValueError)
    assert str(result) == snapshot('created')


@pytest.mark.parametrize('exc_class', [ValueError, TypeError, RuntimeError, AttributeError], ids=repr)
def test_exception_roundtrip(monty_run: RunMonty, exc_class: type[Exception]):
    exc = exc_class('message')
    result = monty_run('x', inputs={'x': exc})
    assert type(result) is exc_class
    assert str(result) == snapshot('message')


def test_exception_subclass_input(monty_run: RunMonty):
    """Custom exception subtypes are converted to their nearest supported base."""

    class MyError(ValueError):
        pass

    exc = MyError('custom')
    result = monty_run('x', inputs={'x': exc})
    # Custom exception becomes ValueError (nearest supported type)
    assert type(result) is ValueError
    assert str(result) == snapshot('custom')


# === Subtype coercion ===
# Monty converts Python subclasses to their base types since it doesn't
# have Python's class system.


def test_int_subclass_input(monty_run: RunMonty):
    class MyInt(int):
        pass

    result = monty_run('x', inputs={'x': MyInt(42)})
    assert type(result) is int
    assert result == snapshot(42)


def test_str_subclass_input(monty_run: RunMonty):
    class MyStr(str):
        pass

    result = monty_run('x', inputs={'x': MyStr('hello')})
    assert type(result) is str
    assert result == snapshot('hello')


def test_list_subclass_input(monty_run: RunMonty):
    class MyList(list[int]):
        pass

    result = monty_run('x', inputs={'x': MyList([1, 2, 3])})
    assert type(result) is list
    assert result == snapshot([1, 2, 3])


def test_dict_subclass_input(monty_run: RunMonty):
    class MyDict(dict[str, int]):
        pass

    result = monty_run('x', inputs={'x': MyDict({'a': 1})})
    assert type(result) is dict
    assert result == snapshot({'a': 1})


def test_tuple_subclass_input(monty_run: RunMonty):
    class MyTuple(tuple[int, ...]):
        pass

    result = monty_run('x', inputs={'x': MyTuple((1, 2))})
    assert type(result) is tuple
    assert result == snapshot((1, 2))


def test_set_subclass_input(monty_run: RunMonty):
    class MySet(set[int]):
        pass

    result = monty_run('x', inputs={'x': MySet({1, 2})})
    assert type(result) is set
    assert result == snapshot({1, 2})


def test_bool_preserves_type(monty_run: RunMonty):
    """Bool is a subclass of int but should be preserved as bool."""
    result = monty_run('x', inputs={'x': True})
    assert type(result) is bool
    assert result is True


def test_return_int(monty_run: RunMonty):
    assert monty_run('x = 4\ntype(x)') is int
    assert monty_run('int') is int


def test_return_exception(monty_run: RunMonty):
    assert monty_run('x = ValueError()\ntype(x)') is ValueError
    assert monty_run('ValueError') is ValueError
    # a stdlib exception class resolves from its module, not `builtins`, and
    # one whose instances need a payload still resolves as its own class
    assert monty_run('import re\nre.error') is re.error
    assert monty_run('import json\njson.JSONDecodeError') is json.JSONDecodeError
    assert monty_run('UnicodeDecodeError') is UnicodeDecodeError


# === BigInt (arbitrary precision integers) ===


def test_bigint_input(monty_run: RunMonty):
    """Passing a large integer (> i64::MAX) as input."""
    big = 2**100
    result = monty_run('x', inputs={'x': big})
    assert result == big
    assert type(result) is int


def test_bigint_output(monty_run: RunMonty):
    """Returning a large integer computed inside Monty."""
    result = monty_run('2**100')
    assert result == 2**100
    assert type(result) is int


def test_bigint_negative_input(monty_run: RunMonty):
    """Passing a large negative integer as input."""
    big_neg = -(2**100)
    result = monty_run('x', inputs={'x': big_neg})
    assert result == big_neg
    assert type(result) is int


def test_int_overflow_to_bigint(monty_run: RunMonty):
    """Small int input that overflows to bigint during computation."""
    max_i64 = 9223372036854775807
    result = monty_run('x + 1', inputs={'x': max_i64})
    assert result == max_i64 + 1
    assert type(result) is int


def test_bigint_arithmetic(monty_run: RunMonty):
    """BigInt arithmetic operations."""
    big = 2**100
    result = monty_run('x * 2 + y', inputs={'x': big, 'y': big})
    assert result == big * 2 + big
    assert type(result) is int


def test_bigint_comparison(monty_run: RunMonty):
    """Comparing bigints with regular ints."""
    big = 2**100
    assert monty_run('x > y', inputs={'x': big, 'y': 42}) is True
    assert monty_run('x > y', inputs={'x': 42, 'y': big}) is False


def test_bigint_in_collection(monty_run: RunMonty):
    """BigInts inside collections."""
    big = 2**100
    result = monty_run('x', inputs={'x': [big, 42, big * 2]})
    assert result == [big, 42, big * 2]
    assert type(result[0]) is int


def test_bigint_as_dict_key(monty_run: RunMonty):
    """BigInt as dictionary key."""
    big = 2**100
    result = monty_run('x', inputs={'x': {big: 'value'}})
    assert result == {big: 'value'}
    assert big in result


def test_bigint_hash_consistency_small_values(monty_run: RunMonty):
    """Hash of small values computed as BigInt must match regular int hash.

    This is critical for dict key lookups: inserting with int and looking up
    with a computed BigInt (or vice versa) must work correctly.
    """
    # Value 42 computed via BigInt arithmetic
    big = 2**100
    computed_42 = monty_run('(x - x) + 42', inputs={'x': big})

    # Hash must match
    assert hash(computed_42) == hash(42), 'hash of computed int must match literal'

    # Dict lookup must work both ways
    d = {42: 'value'}
    assert d[computed_42] == 'value', 'lookup with computed bigint finds int key'

    d2 = {computed_42: 'value'}
    assert d2[42] == 'value', 'lookup with int finds computed bigint key'


def test_bigint_hash_consistency_boundary(monty_run: RunMonty):
    """Hash consistency at i64 boundary values."""
    max_i64 = 9223372036854775807

    # Compute MAX_I64 via BigInt arithmetic
    computed_max = monty_run('(x - 1)', inputs={'x': max_i64 + 1})

    assert hash(computed_max) == hash(max_i64), 'hash at MAX_I64 boundary must match'


def test_bigint_hash_consistency_large_values(monty_run: RunMonty):
    """Equal large BigInts must hash the same."""
    big1 = 2**100
    big2 = 2**100

    # Verify they hash the same in Python first
    assert hash(big1) == hash(big2), 'precondition: equal bigints hash same in Python'

    # Verify hashes match after round-trip through Monty
    result1 = monty_run('x', inputs={'x': big1})
    result2 = monty_run('x', inputs={'x': big2})

    assert hash(result1) == hash(result2), 'equal bigints from Monty must hash same'

    # Dict lookup must work
    d = {result1: 'value'}
    assert d[result2] == 'value', 'lookup with equal bigint works'


# === NamedTuple output ===


def test_namedtuple_sys_version_info(monty_run: RunMonty):
    """sys.version_info returns a proper namedtuple with attribute access."""
    result = monty_run('import sys; sys.version_info')

    # Should have named attribute access
    assert hasattr(result, 'major')
    assert hasattr(result, 'minor')
    assert hasattr(result, 'micro')
    assert hasattr(result, 'releaselevel')
    assert hasattr(result, 'serial')

    assert result.major == snapshot(3)
    assert result.minor == snapshot(15)
    assert result.micro == snapshot(3)
    assert result.releaselevel == snapshot('final')
    assert result.serial == snapshot(0)


def test_namedtuple_sys_version_info_index_access(monty_run: RunMonty):
    """sys.version_info supports both index and attribute access."""
    result = monty_run('import sys; sys.version_info')

    # Index access should work
    assert result[0] == result.major
    assert result[1] == result.minor
    assert result[2] == result.micro


def test_namedtuple_sys_version_info_tuple_comparison(monty_run: RunMonty):
    """sys.version_info can be compared to tuples."""
    result = monty_run('import sys; (sys.version_info.major, sys.version_info.minor, sys.version_info.micro)')
    assert result == snapshot((3, 15, 3))


def test_namedtuple_types_share_one_class(monty_run: RunMonty):
    """Every sandbox namedtuple type decodes to `MontyNamedTuple`, so the sandbox cannot make the host
    build classes, however many types it uses."""
    result = monty_run(
        "from collections import namedtuple\nts = [namedtuple(f'T{i}', ['a']) for i in range(2000)]\n[t(i) for i, t in enumerate(ts)]"
    )
    assert len(result) == 2000
    assert {r.__class__ for r in result} == {MontyNamedTuple}
    assert (result[3]._type_name, result[3].a, result[3]._fields) == snapshot(('T3', 3, ('a',)))


def test_namedtuple_same_type_shares_names(monty_run: RunMonty):
    """Values of one type in a result share their type name and field names."""
    result: Any = monty_run("from collections import namedtuple\nP = namedtuple('P', ['x'])\n[P(1), P(2)]")
    first, second = result
    assert (first.x, second.x) == (1, 2)
    assert first._fields is second._fields
    assert first._type_name is second._type_name


def test_namedtuple_names_not_retained(monty_run: RunMonty):
    """Decoded namedtuple names are freed with their values: `collections.namedtuple`
    compiles field names into code, which makes them immortal on 3.12+."""
    code = "from collections import namedtuple\nnamedtuple('T', ['f' + 'y' * 100_000 + str(i)])(i)"
    monty_run(code, inputs={'i': 1000})  # warm up the pool
    gc.collect()
    tracemalloc.start()
    try:
        for i in range(30):
            assert monty_run(code, inputs={'i': i}) == (i,)
        gc.collect()
        retained, _ = tracemalloc.get_traced_memory()
    finally:
        tracemalloc.stop()
    assert retained < 1_000_000


class P0(NamedTuple):
    pass


class P1(NamedTuple):
    a: object


class P2(NamedTuple):
    a: object
    b: object


def _error(func: Callable[[], object]) -> str:
    """The type and message of the exception `func` raises."""
    with pytest.raises(Exception) as exc_info:
        func()
    return f'{type(exc_info.value).__name__}: {exc_info.value}'


@pytest.mark.parametrize('real_type', [P0, P1, P2], ids=['no_fields', 'one_field', 'two_fields'])
def test_namedtuple_matches_collections(monty_run: RunMonty, real_type: Any):
    """A decoded namedtuple behaves like an instance of the host's own namedtuple class."""
    fields = list(real_type._fields)
    values = tuple(range(len(fields)))
    code = f'from collections import namedtuple\nnamedtuple({real_type.__name__!r}, {fields!r})(*{values!r})'
    decoded: Any = monty_run(code)
    real: Any = real_type(*values)
    assert decoded.__class__ is MontyNamedTuple
    assert decoded == real
    assert hash(decoded) == hash(real)
    assert repr(decoded) == repr(real)
    assert decoded._fields == real._fields
    assert decoded._field_defaults == real._field_defaults
    assert decoded._asdict() == real._asdict()
    assert [getattr(decoded, f) for f in fields] == [getattr(real, f) for f in fields]
    assert repr(decoded._make(reversed(values))) == repr(real._make(reversed(values)))
    assert repr(decoded._replace(**dict.fromkeys(fields, 'r'))) == repr(real._replace(**dict.fromkeys(fields, 'r')))
    assert _error(lambda: decoded._replace(z=1)) == _error(lambda: real._replace(z=1))
    assert _error(lambda: decoded._make([*values, 9])) == _error(lambda: real._make([*values, 9]))
    assert _error(lambda: decoded.z) == _error(lambda: real.z)
    assert repr(copy.copy(decoded)) == repr(real)
    assert repr(pickle.loads(pickle.dumps(decoded))) == repr(real)
    assert hasattr(decoded, '__replace__') == hasattr(real, '__replace__')
    assert decoded.__getnewargs__() == real.__getnewargs__()


def test_namedtuple_fields_shadow_tuple_methods(monty_run: RunMonty):
    """A field named like a tuple method wins, as on a real namedtuple; otherwise the method is there."""
    code = "from collections import namedtuple\n[namedtuple('C', ['count', 'index'])(5, 6), namedtuple('D', ['a'])(1)]"
    result: Any = monty_run(code)
    with_fields, without = result
    assert (with_fields.count, with_fields.index) == (5, 6)
    assert (without.count(1), without.index(1)) == (1, 0)


def test_namedtuple_is_immutable(monty_run: RunMonty):
    p: Any = monty_run("from collections import namedtuple\nnamedtuple('Point', ['x'])(1)")
    assert _error(lambda: setattr(p, 'x', 2)) == snapshot("AttributeError: 'Point' object is immutable")
    assert _error(lambda: setattr(p, 'y', 2)) == snapshot("AttributeError: 'Point' object is immutable")


def test_namedtuple_renamed_field(monty_run: RunMonty):
    """`rename=True` gives fields starting with `_`, which a host namedtuple class could not have."""
    p: Any = monty_run("from collections import namedtuple\nnamedtuple('P', ['a', 'a'], rename=True)(1, 2)")
    assert (p.a, p._1, repr(p)) == snapshot((1, 2, 'P(a=1, _1=2)'))


def test_namedtuple_keeps_type_name_back_into_sandbox(monty_run: RunMonty):
    """A decoded namedtuple crosses back under its sandbox type name, not `MontyNamedTuple`."""
    p = monty_run('import sys\nsys.version_info')
    assert monty_run('import sys\n(repr(p), p.major, p == sys.version_info)', inputs={'p': p}) == snapshot(
        (
            "sys.version_info(major=3, minor=15, micro=3, releaselevel='final', serial=0)",
            3,
            True,
        )
    )


def test_namedtuple_call_arguments_many_types(monty_run: RunMonty):
    """Host-call arguments may use any number of namedtuple types."""
    calls: list[tuple[object, ...]] = []

    def f(*args: object) -> None:
        calls.append(args)

    code = "from collections import namedtuple\nf([namedtuple(f'T{i}', ['a'])(i) for i in range(2000)])"
    monty_run(code, external_lookup={'f': f})
    [(arg,)] = calls
    items: Any = arg
    assert (len(items), repr(items[1999])) == snapshot((2000, 'T1999(a=1999)'))


# === Results the host cannot build ===

# the sandbox reads the class-level default of a field `__init__` never set,
# but class defaults do not cross, so the host proxy's hash cannot find it
UNSET_FIELD_CODE = """
from dataclasses import dataclass

@dataclass(frozen=True)
class K:
    x: int = 0

    def __init__(self):
        pass

{K()}
"""
UNSET_FIELD_ERROR = (
    "MontyRuntimeError(AttributeError: cannot convert the result to a Python value: 'K' object has no attribute 'x')"
)

# keys `k * (2**61 - 1)` all hash to 0 in CPython, but not in the sandbox
KEY_COLLISIONS_ERROR = (
    'MontyRuntimeError(ValueError: cannot convert the result to a Python value: '
    'too many hash collisions among dict or set keys)'
)
SHARED_KEYS_ERROR = (
    'MontyRuntimeError(ValueError: cannot convert the result to a Python value: '
    'dict or set keys nest too many shared values to hash)'
)

UNDECODABLE_RESULTS = [
    pytest.param(UNSET_FIELD_CODE, UNSET_FIELD_ERROR, id='dataclass_key_unset_field'),
    pytest.param(
        '{k * (2**61 - 1): None for k in range(1, 2000)}',
        KEY_COLLISIONS_ERROR,
        id='colliding_dict_keys',
    ),
    pytest.param(
        '{k * (2**61 - 1) for k in range(1, 2000)}',
        KEY_COLLISIONS_ERROR,
        id='colliding_set_items',
    ),
    pytest.param(
        'frozenset(k * (2**61 - 1) for k in range(1, 2000))',
        KEY_COLLISIONS_ERROR,
        id='colliding_frozenset_items',
    ),
    pytest.param(
        # each dict is under the budget alone; the result's arena is not
        '[{k * (2**61 - 1): None for k in range(1, 1000)} for _ in range(3)]',
        KEY_COLLISIONS_ERROR,
        id='colliding_keys_across_dicts',
    ),
    pytest.param(
        # 300 colliding int keys fit the budget; wrapped with a 100-item tuple, each comparison costs more
        '{(tuple(range(100)), k * (2**61 - 1)): None for k in range(1, 300)}',
        KEY_COLLISIONS_ERROR,
        id='colliding_tuple_keys',
    ),
    pytest.param(
        # `a` and `b` are 41 tuple nodes each but 2**40 leaves to hash or compare
        'a = (0,)\nb = (0,)\nfor _ in range(40):\n    a = (a, a)\n    b = (b, b)\n'
        '{(a, 2**61 - 1): None, (b, 2 * (2**61 - 1)): None}',
        SHARED_KEYS_ERROR,
        id='shared_nested_tuple_keys',
    ),
    pytest.param(
        # 2**22 leaves, each a million-bit int that CPython before 3.14 rehashes
        'a = (1 << 1_000_000,)\nfor _ in range(22):\n    a = (a, a)\n{a: None}',
        SHARED_KEYS_ERROR,
        id='shared_big_int_key',
    ),
    pytest.param(
        # colliding big ints differ only in their low digits, so each comparison scans them all
        '{(1 << 80_000) + k * (2**61 - 1): None for k in range(1, 300)}',
        KEY_COLLISIONS_ERROR,
        id='colliding_big_int_keys',
    ),
    pytest.param(
        # the proxy hashes only the hashable fields, skipping the lists its `==` compares in full
        'from dataclasses import dataclass\n'
        '@dataclass\nclass K:\n    xs: list\n    def __hash__(self):\n        return 0\n'
        'base = list(range(1000))\n{K(base + [k]): None for k in range(100)}',
        KEY_COLLISIONS_ERROR,
        id='colliding_dataclass_list_field_keys',
    ),
]


@pytest.mark.parametrize(('code', 'expected'), UNDECODABLE_RESULTS)
def test_undecodable_result_sync(monty_run: RunMonty, code: str, expected: str):
    """A result CPython refuses to build raises `MontyRuntimeError`, not the
    host's own exception with its traceback."""
    with pytest.raises(MontyRuntimeError) as exc_info:
        monty_run(code)
    assert exc_info.value.__cause__ is None
    assert repr(exc_info.value) == expected


@pytest.mark.parametrize(('code', 'expected'), UNDECODABLE_RESULTS)
async def test_undecodable_result_async(code: str, expected: str):
    async with AsyncMonty() as pool:
        async with pool.checkout() as session:
            with pytest.raises(MontyRuntimeError) as exc_info:
                await session.feed_run(code)
    assert repr(exc_info.value) == expected


def test_colliding_keys_under_budget(monty_run: RunMonty):
    """Colliding keys decode while the arena stays under the collision budget."""
    result = monty_run('{k * (2**61 - 1): k for k in range(1, 1000)}')
    assert len(result) == snapshot(999)
    assert result[5 * (2**61 - 1)] == snapshot(5)


def test_big_int_keys_decode(monty_run: RunMonty):
    """Big `int` keys that do not collide stay within the hash budget."""
    result = monty_run('{(1 << 80_000) + k: k for k in range(300)}')
    assert len(result) == snapshot(300)
    assert result[(1 << 80_000) + 7] == snapshot(7)


def test_keys_sharing_a_tuple_decode(monty_run: RunMonty):
    """Keys sharing one large tuple stay within the hash budget."""
    result = monty_run('t = tuple(range(1000))\n{(t, i): i for i in range(2000)}')
    assert len(result) == snapshot(2000)
    assert result[(tuple(range(1000)), 7)] == snapshot(7)


@pytest.mark.parametrize('container', ['list', 'tuple'])
def test_instances_sharing_a_value_decode(monty_run: RunMonty, container: str):
    """Identity-hashed instances sharing one large value stay within the hash budget."""
    result = monty_run(
        'class Obj:\n    def __init__(self, cfg):\n        self.cfg = cfg\n'
        f'cfg = {container}(range(10000))\n{{Obj(cfg) for _ in range(20000)}}'
    )
    assert len(result) == snapshot(20000)


# a leaf-first list exports each level before the next, so export's depth limit never trips
DEEP_CHAIN = 'nodes = [()]\nfor _ in range(2000):\n    nodes.append((nodes[-1],))\n'


def test_deep_key_rejected(monty_run: RunMonty):
    """A key nesting tuples too deeply for CPython's recursive tuple hash is rejected before hashing.
    Hashing each level as it is built keeps the sandbox's (cached) hash shallow."""
    with pytest.raises(MontyRuntimeError) as exc_info:
        monty_run(DEEP_CHAIN + 'for t in nodes:\n    hash(t)\n(nodes, {nodes[-1]: None})')
    assert repr(exc_info.value) == snapshot(
        'MontyRuntimeError(RecursionError: cannot convert the result to a Python value: maximum recursion depth exceeded while hashing a dict or set key)'
    )


def test_deep_tuple_in_dataclass_key(monty_run: RunMonty):
    """A dataclass key is hashed without recursion, so tuples nested inside its fields are not limited.
    The sandbox runs the body `__hash__`; the proxy hashes the field instead."""
    code = (
        'from dataclasses import dataclass\n'
        '@dataclass\nclass K:\n    value: object\n    def __hash__(self):\n        return 0\n'
        '(nodes, {K(nodes[-1]): None}, K(nodes[-1]), K(nodes[-2]))'
    )
    _, keyed, same, other = monty_run(DEEP_CHAIN + code)
    (key,) = keyed
    assert hash(key) == hash(same)
    assert hash(key) != hash(other)


@pytest.mark.parametrize('levels,converts', [(199, True), (200, False)])
def test_nested_tuple_key_depth_limit(monty_run: RunMonty, levels: int, converts: bool):
    """A key may nest 200 tuples, the innermost included."""
    code = f't = ()\nfor _ in range({levels}):\n    t = (t,)\n{{t: 1}}'
    if converts:
        assert list(monty_run(code).values()) == snapshot([1])
    else:
        with pytest.raises(MontyRuntimeError) as exc_info:
            monty_run(code)
        assert repr(exc_info.value) == snapshot(
            'MontyRuntimeError(RecursionError: cannot convert the result to a Python value: maximum recursion depth exceeded while hashing a dict or set key)'
        )


def test_undecodable_result_feed_start(session: MontySession):
    complete = session.feed_start(UNSET_FIELD_CODE)
    assert isinstance(complete, MontyComplete)
    with pytest.raises(MontyRuntimeError) as exc_info:
        complete.output
    assert repr(exc_info.value) == UNSET_FIELD_ERROR


# === User-defined NamedTuple input ===


def test_namedtuple_custom_input_attribute_access(monty_run: RunMonty):
    """User-defined NamedTuple with custom field names can be accessed by attribute."""

    class Person(NamedTuple):
        name: str
        age: int

    assert monty_run('p.name', inputs={'p': Person(name='Alice', age=30)}) == snapshot('Alice')
    assert monty_run('p.age', inputs={'p': Person(name='Alice', age=30)}) == snapshot(30)


def test_namedtuple_custom_input_index_access(monty_run: RunMonty):
    """User-defined NamedTuple supports both attribute and index access."""

    class Point(NamedTuple):
        x: int
        y: int

    assert monty_run('p[0] + p[1]', inputs={'p': Point(x=10, y=20)}) == snapshot(30)


def test_namedtuple_custom_input_multiple_fields(monty_run: RunMonty):
    """NamedTuple with multiple custom field names works correctly."""

    class Config(NamedTuple):
        host: str
        port: int
        debug: bool
        timeout: float

    config = Config(host='localhost', port=8080, debug=True, timeout=30.0)
    assert monty_run("f'{c.host}:{c.port}'", inputs={'c': config}) == snapshot('localhost:8080')
    assert monty_run('c.debug', inputs={'c': config}) is True


def test_namedtuple_custom_input_repr(monty_run: RunMonty):
    """User-defined NamedTuple has correct repr with fully-qualified type name."""

    class Item(NamedTuple):
        name: str
        price: float

    result = monty_run('repr(item)', inputs={'item': Item(name='widget', price=9.99)})
    # Monty uses the full qualified name (module.ClassName) for the type
    assert result == snapshot("test_types.Item(name='widget', price=9.99)")


def test_namedtuple_custom_input_builtin_module(monty_run: RunMonty):
    """A NamedTuple from `builtins` or a private module crosses without a module prefix."""

    class Item(NamedTuple):
        name: str

    Item.__module__ = 'builtins'
    assert monty_run('repr(item)', inputs={'item': Item(name='widget')}) == snapshot("Item(name='widget')")


def test_namedtuple_custom_input_len(monty_run: RunMonty):
    """User-defined NamedTuple supports len()."""

    class Triple(NamedTuple):
        a: int
        b: int
        c: int

    assert monty_run('len(t)', inputs={'t': Triple(a=1, b=2, c=3)}) == snapshot(3)


def test_namedtuple_custom_input_roundtrip(monty_run: RunMonty):
    """User-defined NamedTuple can be passed through and returned."""

    class Pair(NamedTuple):
        first: int
        second: int

    result = monty_run('p', inputs={'p': Pair(first=1, second=2)})
    # Returns a namedtuple-like object (not the same Python class)
    assert result[0] == snapshot(1)
    assert result[1] == snapshot(2)
    assert result.first == snapshot(1)
    assert result.second == snapshot(2)


def test_namedtuple_custom_missing_attr_error(monty_run: RunMonty):
    """Accessing non-existent attribute on custom NamedTuple raises AttributeError."""

    class Simple(NamedTuple):
        value: int

    with pytest.raises(MontyRuntimeError) as exc_info:
        monty_run('s.nonexistent', inputs={'s': Simple(value=42)})
    # Monty uses the full qualified name (module.ClassName) for the type
    assert "AttributeError: 'test_types.Simple' object has no attribute 'nonexistent'" in str(exc_info.value)


# === Unsupported type conversion ===


def test_unsupported_type_raises_type_error(monty_run: RunMonty):
    """Passing an unsupported type raises a MontyConversionError."""
    with pytest.raises(MontyConversionError, match='Cannot convert') as exc_info:
        monty_run('x', inputs={'x': re.compile('foo')})
    assert isinstance(exc_info.value.exception(), TypeError)


# === Callable/function input ===


def test_callable_input(monty_run: RunMonty):
    """Functions passed as input are converted to MontyObject::Function with name."""
    # Function objects are output as their name string
    assert monty_run('x', inputs={'x': len}) == snapshot('len')


def test_lambda_input(monty_run: RunMonty):
    """Lambda functions are converted with name '<lambda>'."""
    assert monty_run('x', inputs={'x': lambda: None}) == snapshot('<lambda>')


# === Timezone edge cases ===


def test_utc_timezone_input_roundtrip(monty_run: RunMonty):
    """datetime.timezone.utc singleton roundtrips correctly."""
    result = monty_run('x', inputs={'x': datetime.timezone.utc})
    assert result == datetime.timezone.utc
    assert repr(result) == snapshot('datetime.timezone.utc')


def test_negative_timezone_offset(monty_run: RunMonty):
    """Negative timezone offsets roundtrip correctly."""
    tz = datetime.timezone(datetime.timedelta(hours=-5))
    result = monty_run('x', inputs={'x': tz})
    assert repr(result) == snapshot('datetime.timezone(datetime.timedelta(days=-1, seconds=68400))')


def test_aware_datetime_fixed_offset_roundtrip(monty_run: RunMonty):
    """Datetime with non-UTC fixed offset roundtrips correctly."""
    tz = datetime.timezone(datetime.timedelta(hours=5, minutes=30))
    dt = datetime.datetime(2024, 6, 15, 14, 30, 0, tzinfo=tz)
    result = monty_run('x', inputs={'x': dt})
    assert (type(result).__name__, repr(result)) == snapshot(
        (
            'datetime',
            'datetime.datetime(2024, 6, 15, 14, 30, tzinfo=datetime.timezone(datetime.timedelta(seconds=19800)))',
        )
    )


def test_aware_datetime_named_timezone_roundtrip(monty_run: RunMonty):
    """Datetime with a named timezone roundtrips correctly."""
    tz = datetime.timezone(datetime.timedelta(hours=-5), 'EST')
    dt = datetime.datetime(2024, 12, 25, 8, 0, 0, tzinfo=tz)
    result = monty_run('x', inputs={'x': dt})
    assert (type(result).__name__, repr(result)) == snapshot(
        (
            'datetime',
            "datetime.datetime(2024, 12, 25, 8, 0, tzinfo=datetime.timezone(datetime.timedelta(days=-1, seconds=68400), 'EST'))",
        )
    )


# === zoneinfo timezone conversion ===


def test_zoneinfo_datetime_summer(monty_run: RunMonty):
    """Datetime with zoneinfo.ZoneInfo tzinfo converts with DST offset."""
    tz = zoneinfo.ZoneInfo('America/New_York')
    dt = datetime.datetime(2024, 6, 15, 12, 0, 0, tzinfo=tz)
    result = monty_run('x', inputs={'x': dt})
    # Summer: EDT = UTC-4
    assert result.utcoffset() == snapshot(datetime.timedelta(days=-1, seconds=72000))
    assert result.tzname() == snapshot('EDT')


def test_zoneinfo_datetime_winter(monty_run: RunMonty):
    """Datetime with zoneinfo.ZoneInfo tzinfo converts with standard offset."""
    tz = zoneinfo.ZoneInfo('America/New_York')
    dt = datetime.datetime(2024, 1, 15, 12, 0, 0, tzinfo=tz)
    result = monty_run('x', inputs={'x': dt})
    # Winter: EST = UTC-5
    assert result.utcoffset() == snapshot(datetime.timedelta(days=-1, seconds=68400))
    assert result.tzname() == snapshot('EST')


def test_zoneinfo_datetime_utc(monty_run: RunMonty):
    """Datetime with zoneinfo UTC converts correctly."""
    tz = zoneinfo.ZoneInfo('UTC')
    dt = datetime.datetime(2024, 6, 15, 12, 0, 0, tzinfo=tz)
    result = monty_run('x', inputs={'x': dt})
    assert result.utcoffset() == snapshot(datetime.timedelta(0))
    assert result.tzname() == snapshot('UTC')


def test_zoneinfo_datetime_positive_offset(monty_run: RunMonty):
    """Datetime with a positive-offset zoneinfo timezone."""
    tz = zoneinfo.ZoneInfo('Asia/Kolkata')
    dt = datetime.datetime(2024, 6, 15, 12, 0, 0, tzinfo=tz)
    result = monty_run('x', inputs={'x': dt})
    # IST = UTC+5:30
    assert result.utcoffset() == snapshot(datetime.timedelta(seconds=19800))
    assert result.tzname() == snapshot('IST')


def test_zoneinfo_datetime_preserves_fields(monty_run: RunMonty):
    """All datetime fields are preserved when converting with zoneinfo tzinfo."""
    tz = zoneinfo.ZoneInfo('Europe/London')
    dt = datetime.datetime(2024, 7, 20, 15, 45, 30, 123456, tzinfo=tz)
    result = monty_run('x', inputs={'x': dt})
    assert (result.year, result.month, result.day) == snapshot((2024, 7, 20))
    assert (result.hour, result.minute, result.second) == snapshot((15, 45, 30))
    assert result.microsecond == snapshot(123456)


def test_zoneinfo_standalone_raises_type_error(monty_run: RunMonty):
    """Standalone ZoneInfo objects (without a datetime) are not convertible."""
    tz = zoneinfo.ZoneInfo('America/New_York')
    with pytest.raises(MontyConversionError, match='Cannot convert') as exc_info:
        monty_run('x', inputs={'x': tz})
    assert isinstance(exc_info.value.exception(), TypeError)


# === Timedelta edge cases ===


def test_timedelta_zero(monty_run: RunMonty):
    """Zero timedelta roundtrips correctly."""
    result = monty_run('x', inputs={'x': datetime.timedelta(0)})
    assert (type(result).__name__, repr(result)) == snapshot(('timedelta', 'datetime.timedelta(0)'))


def test_timedelta_days_only(monty_run: RunMonty):
    """Timedelta with only days component."""
    result = monty_run('x', inputs={'x': datetime.timedelta(days=30)})
    assert (type(result).__name__, repr(result)) == snapshot(('timedelta', 'datetime.timedelta(days=30)'))


# === Path conversion ===


def test_path_input_roundtrip(monty_run: RunMonty):
    """pathlib.PurePosixPath input roundtrips correctly."""
    result = monty_run('x', inputs={'x': pathlib.PurePosixPath('/usr/local/bin')})
    assert type(result).__name__ == snapshot('PurePosixPath')
    assert str(result) == snapshot('/usr/local/bin')


def test_posix_path_input(monty_run: RunMonty):
    """pathlib.PosixPath (subclass of PurePosixPath) is accepted."""
    result = monty_run('x', inputs={'x': pathlib.PosixPath('/tmp')})
    # PosixPath is converted via PurePosixPath
    assert type(result).__name__ == snapshot('PurePosixPath')
    assert str(result) == snapshot('/tmp')


# === Additional subclass coercion ===


def test_float_subclass_input(monty_run: RunMonty):
    class MyFloat(float):
        pass

    result = monty_run('x', inputs={'x': MyFloat(3.14)})
    assert type(result) is float
    assert result == snapshot(3.14)


def test_bytes_subclass_input(monty_run: RunMonty):
    class MyBytes(bytes):
        pass

    result = monty_run('x', inputs={'x': MyBytes(b'hello')})
    assert type(result) is bytes
    assert result == snapshot(b'hello')


def test_frozenset_subclass_input(monty_run: RunMonty):
    class MyFrozenSet(frozenset[int]):
        pass

    result = monty_run('x', inputs={'x': MyFrozenSet([1, 2, 3])})
    assert type(result) is frozenset
    assert result == snapshot(frozenset({1, 2, 3}))
