# /// monty
# cpython-main-module = true
# ///

import annotationlib
import binascii
import collections
import csv
import dataclasses
import datetime
import decimal
import functools
import io
import itertools
import pathlib
import random
import re
import statistics
import sys
import textwrap
import tomllib
import typing

# === Builtin types ===
for ty, name in [
    (int, 'int'),
    (float, 'float'),
    (complex, 'complex'),
    (bool, 'bool'),
    (str, 'str'),
    (bytes, 'bytes'),
    (list, 'list'),
    (dict, 'dict'),
    (tuple, 'tuple'),
    (set, 'set'),
    (frozenset, 'frozenset'),
    (range, 'range'),
    (slice, 'slice'),
    (object, 'object'),
    (type, 'type'),
    (property, 'property'),
    (classmethod, 'classmethod'),
    (staticmethod, 'staticmethod'),
    (map, 'map'),
    (filter, 'filter'),
    (type(None), 'NoneType'),
    (type(...), 'ellipsis'),
    (type(NotImplemented), 'NotImplementedType'),
    (BaseException, 'BaseException'),
    (Exception, 'Exception'),
    (ValueError, 'ValueError'),
    (TypeError, 'TypeError'),
    (KeyError, 'KeyError'),
    (OSError, 'OSError'),
    (BlockingIOError, 'BlockingIOError'),
]:
    assert ty.__name__ == name
    assert ty.__qualname__ == name
    assert ty.__module__ == 'builtins'
    assert ty.__doc__ is None or isinstance(ty.__doc__, str)


# === Native stdlib types ===
@dataclasses.dataclass
class SampleDataclass:
    x: int


uses_pydecimal = sys.platform != 'monty' and type(decimal.Decimal.__new__).__name__ == 'function'
signal_type, signal_module = ('dict', 'builtins') if uses_pydecimal else ('SignalDict', 'abc')
for stdlib_ty, qualname, modname in [
    (datetime.date, 'date', 'datetime'),
    (datetime.datetime, 'datetime', 'datetime'),
    (datetime.time, 'time', 'datetime'),
    (datetime.timedelta, 'timedelta', 'datetime'),
    (datetime.timezone, 'timezone', 'datetime'),
    (collections.deque, 'deque', 'collections'),
    (collections.defaultdict, 'defaultdict', 'collections'),
    (collections.Counter, 'Counter', 'collections'),
    (re.Pattern, 'Pattern', 're'),
    (re.Match, 'Match', 're'),
    (re.PatternError, 'PatternError', 're'),
    (decimal.Decimal, 'Decimal', 'decimal'),
    (decimal.Context, 'Context', 'decimal'),
    (type(decimal.getcontext().flags), signal_type, signal_module),
    (functools.partial, 'partial', 'functools'),
    (itertools.chain, 'chain', 'itertools'),
    (itertools.count, 'count', 'itertools'),
    (random.Random, 'Random', 'random'),
    (csv.DictReader, 'DictReader', 'csv'),
    (csv.DictWriter, 'DictWriter', 'csv'),
    (csv.Error, 'Error', '_csv'),
    (io.StringIO, 'StringIO', '_io'),
    (io.BytesIO, 'BytesIO', '_io'),
    (io.UnsupportedOperation, 'UnsupportedOperation', 'io'),
    (type(dataclasses.field()), 'Field', 'dataclasses'),
    (type(SampleDataclass.__dataclass_params__), '_DataclassParams', 'dataclasses'),
    (dataclasses.FrozenInstanceError, 'FrozenInstanceError', 'dataclasses'),
    (annotationlib.ForwardRef, 'ForwardRef', 'annotationlib'),
    (annotationlib.Format, 'Format', 'annotationlib'),
    (tomllib.TOMLDecodeError, 'TOMLDecodeError', 'tomllib'),
    (binascii.Error, 'Error', 'binascii'),
    (binascii.Incomplete, 'Incomplete', 'binascii'),
    (statistics.StatisticsError, 'StatisticsError', 'statistics'),
    (typing.Union, 'Union', 'typing'),
    (type(list[int]), 'GenericAlias', 'types'),
]:
    assert stdlib_ty.__name__ == qualname
    assert stdlib_ty.__qualname__ == qualname
    assert stdlib_ty.__module__ == modname
    assert stdlib_ty.__doc__ is None or isinstance(stdlib_ty.__doc__, str)

path_ty = type(pathlib.Path())
assert path_ty.__name__ in ('PosixPath', 'WindowsPath'), 'expected PosixPath or WindowsPath'
assert path_ty.__qualname__ == path_ty.__name__
assert path_ty.__module__ == 'pathlib'
assert path_ty.__doc__ is None or isinstance(path_ty.__doc__, str)

# === GenericAlias forwards dunders to origin ===
assert list[int].__name__ == 'list'
assert list[int].__qualname__ == 'list'
assert list[int].__module__ == 'builtins'
assert collections.deque[int].__name__ == 'deque'
assert collections.deque[int].__qualname__ == 'deque'
assert collections.deque[int].__module__ == 'collections'


# === User-defined classes ===
class Simple:
    pass


assert Simple.__name__ == 'Simple'
assert Simple.__qualname__ == 'Simple'
assert Simple.__module__ == '__main__'
assert Simple.__doc__ is None
assert Simple().__module__ == '__main__'
assert Simple().__doc__ is None

try:
    Simple().__qualname__
    assert False, 'instances should not inherit __qualname__'
except AttributeError as e:
    assert str(e) == "'Simple' object has no attribute '__qualname__'"


# === Explicit overrides in class body ===
class Explicit:
    "Explicit docstring"

    __module__ = 'my.custom.module'
    __qualname__ = 'Custom.Explicit'


assert Explicit.__doc__ == 'Explicit docstring'
assert Explicit.__module__ == 'my.custom.module'
assert Explicit.__qualname__ == 'Custom.Explicit'
assert Explicit().__doc__ == 'Explicit docstring'
assert Explicit().__module__ == 'my.custom.module'

try:
    Explicit().__qualname__
    assert False, 'instances should not inherit explicit class __qualname__'
except AttributeError as e:
    assert str(e) == "'Explicit' object has no attribute '__qualname__'"

# === __qualname__ validation ===
try:
    type('BadQual', (), {'__qualname__': 123})
    assert False, 'expected TypeError'
except TypeError as e:
    assert str(e) == 'type __qualname__ must be a str, not int'

try:
    type('BadQualNone', (), {'__qualname__': None})
    assert False, 'expected TypeError'
except TypeError as e:
    assert str(e) == 'type __qualname__ must be a str, not NoneType'

try:
    Simple.__qualname__ = 123
    assert False, 'expected TypeError'
except TypeError as e:
    assert str(e) == "can only assign string to Simple.__qualname__, not 'int'"

try:
    Simple.__qualname__ = None
    assert False, 'expected TypeError'
except TypeError as e:
    assert str(e) == "can only assign string to Simple.__qualname__, not 'NoneType'"


# === Subclassing does not inherit base __qualname__ or __module__ ===
class Child(Explicit):
    pass


assert Child.__name__ == 'Child'
assert Child.__qualname__ == 'Child'
assert Child.__module__ == '__main__'
assert Child.__doc__ is None
assert Child().__module__ == '__main__'


# === Rebinding __qualname__ and __module__ on user classes ===
class MutableMeta:
    pass


MutableMeta.__qualname__ = 'RenamedMeta'
MutableMeta.__module__ = 'other.mod'
assert MutableMeta.__qualname__ == 'RenamedMeta'
assert MutableMeta.__module__ == 'other.mod'
assert MutableMeta().__module__ == 'other.mod'

# === Calling non-callable introspection attributes via CallAttr ===
try:
    int.__qualname__()
    assert False, 'expected TypeError'
except TypeError as e:
    assert str(e) == "'str' object is not callable"

try:
    Simple.__qualname__()
    assert False, 'expected TypeError'
except TypeError as e:
    assert str(e) == "'str' object is not callable"

try:
    Simple.__module__()
    assert False, 'expected TypeError'
except TypeError as e:
    assert str(e) == "'str' object is not callable"

# === Dynamic 3-arg type() ===
Dyn = type('Dyn', (), {})
assert Dyn.__name__ == 'Dyn'
assert Dyn.__qualname__ == 'Dyn'
assert Dyn.__module__ == '__main__'
assert Dyn.__doc__ is None
assert Dyn().__module__ == '__main__'

heap_name = ''.join(['DynamicHeap', 'ClassName'])
DynRetained = type(heap_name, (), {})
assert DynRetained.__name__ is heap_name
assert DynRetained.__qualname__ is heap_name
heap_qualname = ''.join(['OuterLongDynamic.', 'HeapClassName'])
DynRetained.__qualname__ = heap_qualname
assert DynRetained.__qualname__ is heap_qualname
assert DynRetained.__name__ is heap_name

DynCustom = type(
    'DynCustom',
    (),
    {
        '__module__': 'dyn.mod',
        '__qualname__': 'Outer.DynCustom',
        '__doc__': 'Dynamic doc',
    },
)
assert DynCustom.__name__ == 'DynCustom'
assert DynCustom.__qualname__ == 'Outer.DynCustom'
assert DynCustom.__module__ == 'dyn.mod'
assert DynCustom.__doc__ == 'Dynamic doc'

# === Vendored stdlib class introspection ===
assert textwrap.TextWrapper.__name__ == 'TextWrapper'
assert textwrap.TextWrapper.__qualname__ == 'TextWrapper'
assert textwrap.TextWrapper.__module__ == 'textwrap'
assert isinstance(textwrap.TextWrapper.__doc__, str)

# === Class defined inside exec() with custom __name__ ===
ns = {'__name__': 'pkg.submod'}
exec('class InExec:\n    pass\nDynExec = type("DynExec", (), {})\n', ns)
assert ns['InExec'].__module__ == 'pkg.submod'
assert ns['InExec'].__qualname__ == 'InExec'
assert ns['InExec']().__module__ == 'pkg.submod'
assert ns['DynExec'].__module__ == 'pkg.submod'
assert ns['DynExec'].__qualname__ == 'DynExec'
