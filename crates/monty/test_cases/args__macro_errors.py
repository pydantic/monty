# Argument-extraction errors emitted by the `#[derive(FromArgs)]` macro.
#
# This file is the source of truth for every error path the macro (and
# the runtime binder in `crates/monty/src/args/bind_native.rs`) can produce,
# exercising each across the style families (`def`, `clinic`, `c`,
# `c_named`, `unpack`) and the `at_most_total` modifier.
#
# Each section names the error path being tested. Where Monty's wording
# matches CPython byte-for-byte the assert is unconditional; where Monty
# qualifies method names that CPython leaves bare (e.g. `str.expandtabs()`
# vs `expandtabs()`).
import asyncio
import base64
import binascii
import bisect
import copy
import datetime
import json
import math
import re
import sys
import unicodedata
from decimal import Decimal

is_monty = sys.platform == 'monty'

# === Static keyword matching: ASCII and multi-character names ===
assert base64.b64encode(s=b'a') == b'YQ=='
assert base64.a85encode(b=b'') == b''
assert base64.b64decode(s='YQ==') == b'a'
assert base64.b64decode(**{'S'.lower(): 'YQ=='}) == b'a'
assert base64.b64decode(**{'s': '-w==', ''.join(['alt', 'chars']): b'-_'}) == b'\xfb'

for key in ['s', 'S'.lower()]:
    try:
        base64.b64decode('YQ==', **{key: 'Yg=='})
        assert False, 'expected duplicate keyword to fail'
    except TypeError as e:
        assert str(e) == "b64decode() got multiple values for argument 's'"

for key in ['Z', 'z'.upper(), ''.join(['un', 'known'])]:
    try:
        base64.b64decode('YQ==', **{key: 'Yg=='})
        assert False, 'expected unknown keyword to fail'
    except TypeError as e:
        assert str(e) == f"b64decode() got an unexpected keyword argument '{key}'"

# === Math aggregations: positional-only calls and keyword-only start ===
for function, args, kwargs, message in [
    (math.hypot, (), {'x': 1}, 'math.hypot() takes no keyword arguments'),
    (math.hypot, ('bad',), {'x': 1}, 'math.hypot() takes no keyword arguments'),
    (math.fsum, (), {}, 'math.fsum() takes exactly one argument (0 given)'),
    (math.fsum, ([], []), {}, 'math.fsum() takes exactly one argument (2 given)'),
    (math.fsum, (), {'seq': []}, 'math.fsum() takes no keyword arguments'),
    (math.dist, (), {}, 'dist expected 2 arguments, got 0'),
    (math.dist, ([], [], []), {}, 'dist expected 2 arguments, got 3'),
    (math.dist, (), {'p': [], 'q': []}, 'math.dist() takes no keyword arguments'),
    (math.sumprod, ([],), {}, 'sumprod expected 2 arguments, got 1'),
    (math.sumprod, ([], [], []), {}, 'sumprod expected 2 arguments, got 3'),
    (math.sumprod, (), {'p': [], 'q': []}, 'math.sumprod() takes no keyword arguments'),
    (math.prod, (), {}, 'prod() takes exactly 1 positional argument (0 given)'),
    (math.prod, ([], 2), {}, 'prod() takes exactly 1 positional argument (2 given)'),
    (math.prod, (), {'iterable': []}, 'prod() takes exactly 1 positional argument (0 given)'),
    (math.prod, ([],), {'bogus': 1}, "prod() got an unexpected keyword argument 'bogus'"),
    (math.prod, (1,), {'bogus': 1}, "prod() got an unexpected keyword argument 'bogus'"),
    (math.prod, ([], 2), {'bogus': 1}, 'prod() takes at most 2 arguments (3 given)'),
    (math.prod, ([],), {'start': 1, 'bogus': 1}, 'prod() takes at most 2 arguments (3 given)'),
    (math.fma, (), {}, 'fma expected 3 arguments, got 0'),
    (math.fma, (1, 2, 3, 4), {}, 'fma expected 3 arguments, got 4'),
    (math.fma, (), {'x': 1, 'y': 2, 'z': 3}, 'math.fma() takes no keyword arguments'),
    (math.fma, ('bad', 2, 3), {'x': 1}, 'math.fma() takes no keyword arguments'),
    (math.nextafter, (1.0,), {}, 'nextafter() takes exactly 2 positional arguments (1 given)'),
    (math.nextafter, (1.0, 2.0, 3), {}, 'nextafter() takes exactly 2 positional arguments (3 given)'),
    (math.nextafter, (), {'x': 1.0, 'y': 2.0}, 'nextafter() takes exactly 2 positional arguments (0 given)'),
    (math.nextafter, (1.0, 2.0), {'x': 1.0}, "nextafter() got an unexpected keyword argument 'x'"),
    (math.nextafter, (1.0, 2.0, 3), {'steps': 1}, 'nextafter() takes at most 3 arguments (4 given)'),
    (math.nextafter, (1.0, 2.0), {'steps': 1, 'bogus': 1}, 'nextafter() takes at most 3 arguments (4 given)'),
]:
    try:
        function(*args, **kwargs)
        assert False, 'invalid math arguments must fail'
    except TypeError as e:
        assert str(e) == message, (str(e), message)

# =====================================================================
# === Clinic style (the default — plus `def` for pure-Python targets) ===
# =====================================================================

# === Python: unknown kwarg ===
try:
    [1, 2].sort(bogus=1)
    assert False, 'list.sort with unknown kwarg should raise'
except TypeError as e:
    assert str(e) == "sort() got an unexpected keyword argument 'bogus'", f'py-unknown-kw: {e}'

try:
    sorted([1], bogus=1)
    assert False, 'sorted with unknown kwarg should raise'
except TypeError as e:
    # CPython's sorted() delegates internally to list.sort, so the
    # kwarg-name error surfaces as `sort()`. Monty matches because
    # `builtin_sorted` parses kwargs via the same `ListSortArgs` /
    # `parse_and_sort` entry point as `list.sort`.
    assert str(e) == "sort() got an unexpected keyword argument 'bogus'", f'py-unknown-kw-sorted: {e}'

# Unknown kwarg still wins after valid kwargs are accepted.
try:
    sorted([1], key=None, bogus=1)
    assert False, 'sorted valid+unknown kwarg should raise'
except TypeError as e:
    assert str(e) == "sort() got an unexpected keyword argument 'bogus'", f'py-mixed-kw-sorted: {e}'

# Passing `iterable=` as a kwarg routes through `ListSortArgs`, which
# doesn't have an `iterable` slot — so the unknown-kwarg error fires
# (via `sort()`) instead of the sorted() arity error.
try:
    sorted([1], iterable=[2])
    assert False, 'sorted with iterable= kwarg should raise'
except TypeError as e:
    assert str(e) == "sort() got an unexpected keyword argument 'iterable'", f'py-iterable-kw-routed: {e}'

# === Python: pos_or_keyword conflict ('multiple values for argument') ===
# `re.split(pattern, string, pattern=...)` is a pos_or_keyword conflict.
# Monty's wording matches CPython's def-style here.
try:
    re.split('a', 'banana', pattern='b')
    assert False, 're.split with pos+kw conflict should raise'
except TypeError as e:
    assert str(e) == "split() got multiple values for argument 'pattern'", f'py-pos-kw: {e}'

# === Python: def-style kwarg errors beat too-many-positional ===
# CPython's `def` binding processes keyword arguments before its
# too-many-positional check, so unexpected-kwarg and multiple-values
# errors win even when there are also excess positionals.
try:
    re.sub('a', 'b', 'c', 'd', 'e', 'f', bogus=1)
    assert False, 're.sub with excess positionals + unknown kwarg should raise unknown-kwarg'
except TypeError as e:
    assert str(e) == "sub() got an unexpected keyword argument 'bogus'", f'py-def-kw-beats-overflow: {e}'

try:
    re.sub('a', 'b', 'c', 'd', 'e', 'f', pattern='x')
    assert False, 're.sub with excess positionals + duplicate kwarg should raise multiple-values'
except TypeError as e:
    assert str(e) == "sub() got multiple values for argument 'pattern'", f'py-def-dup-beats-overflow: {e}'

# When every kwarg binds cleanly to a keyword-only param, the overflow
# fires and counts them in the `(and N keyword-only argument(s))` suffix.
try:
    json.dumps(1, 2, indent=0)
    assert False, 'json.dumps with excess positional + kw-only kwarg should raise overflow'
except TypeError as e:
    assert str(e) == (
        'dumps() takes 1 positional argument but 2 positional arguments (and 1 keyword-only argument) were given'
    ), f'py-def-overflow-kwonly: {e}'

# `json.load` / `json.dump` bind like `loads` / `dumps` with the file object
# as an extra positional; unknown keywords name the CPython decoder / encoder
# constructor that would have rejected them.
try:
    json.load()
    assert False, 'json.load() should raise missing'
except TypeError as e:
    assert str(e) == "load() missing 1 required positional argument: 'fp'"

try:
    json.load(1, 2)
    assert False, 'json.load(1, 2) should raise overflow'
except TypeError as e:
    assert str(e) == 'load() takes 1 positional argument but 2 were given'

try:
    json.load(1, fp=2)
    assert False, 'json.load(1, fp=2) should raise multiple-values'
except TypeError as e:
    assert str(e) == "load() got multiple values for argument 'fp'"


# CPython reads `fp` before `loads` rejects the keyword, so the object needs a `read`.
class _JsonReader:
    def read(self):
        return '1'


try:
    json.load(_JsonReader(), bogus=2)
    assert False, 'json.load(bogus=) should raise'
except TypeError as e:
    assert str(e) == "JSONDecoder.__init__() got an unexpected keyword argument 'bogus'"

try:
    json.loads('1', bogus=2)
    assert False, 'json.loads(bogus=) should raise'
except TypeError as e:
    assert str(e) == "JSONDecoder.__init__() got an unexpected keyword argument 'bogus'"

try:
    json.dump()
    assert False, 'json.dump() should raise missing'
except TypeError as e:
    assert str(e) == "dump() missing 2 required positional arguments: 'obj' and 'fp'"

try:
    json.dump(1)
    assert False, 'json.dump(1) should raise missing'
except TypeError as e:
    assert str(e) == "dump() missing 1 required positional argument: 'fp'"

try:
    json.dump(1, 2, 3)
    assert False, 'json.dump(1, 2, 3) should raise overflow'
except TypeError as e:
    assert str(e) == 'dump() takes 2 positional arguments but 3 were given'

try:
    json.dump(1, 2, obj=3)
    assert False, 'json.dump(1, 2, obj=3) should raise multiple-values'
except TypeError as e:
    assert str(e) == "dump() got multiple values for argument 'obj'"

try:
    json.dump(1, 2, bogus=3)
    assert False, 'json.dump(bogus=) should raise'
except TypeError as e:
    assert str(e) == "JSONEncoder.__init__() got an unexpected keyword argument 'bogus'"

# === Python: missing required positional (PyArg_UnpackKeywords wording derived from `pos_only`) ===
try:
    'abc'.replace('a')
    assert False, 'str.replace() missing arg should raise'
except TypeError as e:
    assert str(e) == 'replace() takes at least 2 positional arguments (1 given)', f'py-missing-pos: {e}'

# === Python: too-many positional (per-arg fallback — no at_most_total) ===
try:
    {}.update({1: 2}, {3: 4})
    assert False, 'dict.update too many should raise'
except TypeError as e:
    assert str(e) == 'update expected at most 1 argument, got 2', f'py-toomany-pos: {e}'

# === Python: duplicate kw_only via ** unpacking ===
# When both kwarg sources name the same key, Python's call machinery
# emits the duplicate error before the function is invoked — this is
# the bytecode-VM's `MethodDictMerge` opcode in Monty's case, NOT
# FromArgs. The opcode peeks the receiver from the stack at a known
# depth and qualifies the bare method name with the receiver's Python
# type, matching CPython's `list.sort()` wording byte-for-byte.
try:
    [1, 2].sort(key=int, **{'key': str})
    assert False, 'duplicate kw via ** should raise'
except TypeError as e:
    assert str(e) == "list.sort() got multiple values for keyword argument 'key'", f'py-dup-kw-only: {e}'

# Same path on a different receiver type confirms the qualifier really
# comes from the receiver, not a hard-coded name.
try:
    {}.update(a=1, **{'a': 2})
    assert False, 'dict.update duplicate kw via ** should raise'
except TypeError as e:
    assert str(e) == "dict.update() got multiple values for keyword argument 'a'", f'py-dup-kw-dict: {e}'

# === Python: at_most_total (str.expandtabs / str.splitlines / re.Match.groupdict) ===
try:
    'hello'.expandtabs(4, tabsize=8)
    assert False, 'expandtabs pos+kw should raise via at_most_total pre-count'
except TypeError as e:
    assert str(e) == 'expandtabs() takes at most 1 argument (2 given)', f'py-atmost-total-1: {e}'

try:
    'hello'.splitlines(True, keepends=False)
    assert False, 'splitlines pos+kw should raise via at_most_total pre-count'
except TypeError as e:
    assert str(e) == 'splitlines() takes at most 1 argument (2 given)', f'py-atmost-total-2: {e}'

m = re.match(r'(?P<x>.)', 'a')
assert m is not None
try:
    m.groupdict('N/A', default='N/A')
    assert False, 'groupdict pos+kw should raise via at_most_total pre-count'
except TypeError as e:
    assert str(e) == 'groupdict() takes at most 1 argument (2 given)', f'py-atmost-total-3: {e}'

try:
    re.compile('a').findall('a', 0, 1, 2)
    assert False, 'expected too many arguments'
except TypeError as e:
    assert str(e) == 'findall() takes at most 3 arguments (4 given)'

try:
    re.compile('a').finditer(b'', pos=None)
    assert False, 'invalid pos should precede the subject type error'
except TypeError as e:
    assert str(e) == "'NoneType' object cannot be interpreted as an integer"

# === at_most_total: the all-keyword pivot ===
# Both C parsers say "keyword argument" when the call passed no positionals
# at all (the `nargs == 0` branch in vgetargskeywords /
# vgetargskeywordsfast_impl); one positional is enough to drop it again.
try:
    'hello'.expandtabs(tabsize=8, bogus=1)
    assert False, 'expandtabs all-keyword overflow should raise'
except TypeError as e:
    assert str(e) == 'expandtabs() takes at most 1 keyword argument (2 given)', f'py-atmost-kw-1: {e}'

try:
    round(number=1, ndigits=2, bogus=3)
    assert False, 'round all-keyword overflow should raise'
except TypeError as e:
    assert str(e) == 'round() takes at most 2 keyword arguments (3 given)', f'named-atmost-kw: {e}'

try:
    int(x='1', base=10, bogus=2)
    assert False, 'int all-keyword overflow should raise'
except TypeError as e:
    assert str(e) == 'int() takes at most 2 keyword arguments (3 given)', f'vectorcall-atmost-kw: {e}'

# === at_most_total: str/bytes split, rsplit, replace, bytes.splitlines ===
for call, expected in [
    (lambda: 'a'.split(',', 1, 2), 'split() takes at most 2 arguments (3 given)'),
    (lambda: 'a'.split(',', 1, bogus=1), 'split() takes at most 2 arguments (3 given)'),
    (lambda: 'a'.split(',', 1, maxsplit=2), 'split() takes at most 2 arguments (3 given)'),
    (lambda: 'a'.split(sep=',', maxsplit=1, bogus=1), 'split() takes at most 2 keyword arguments (3 given)'),
    (lambda: 'a'.rsplit(',', 1, 2), 'rsplit() takes at most 2 arguments (3 given)'),
    (lambda: 'a'.rsplit(',', 1, bogus=1), 'rsplit() takes at most 2 arguments (3 given)'),
    (lambda: 'a'.rsplit(sep=',', maxsplit=1, bogus=1), 'rsplit() takes at most 2 keyword arguments (3 given)'),
    (lambda: 'a'.replace('b', 'c', 1, 2), 'replace() takes at most 3 arguments (4 given)'),
    (lambda: 'a'.replace('b', 'c', 1, bogus=1), 'replace() takes at most 3 arguments (4 given)'),
    (lambda: 'a'.replace('b', 'c', 1, count=2), 'replace() takes at most 3 arguments (4 given)'),
    (lambda: 'a'.replace(count=1, a=2, b=3, c=4), 'replace() takes at most 3 keyword arguments (4 given)'),
    (lambda: b'a'.split(b',', 1, 2), 'split() takes at most 2 arguments (3 given)'),
    (lambda: b'a'.split(b',', 1, bogus=1), 'split() takes at most 2 arguments (3 given)'),
    (lambda: b'a'.split(b',', 1, maxsplit=2), 'split() takes at most 2 arguments (3 given)'),
    (lambda: b'a'.split(sep=b',', maxsplit=1, bogus=1), 'split() takes at most 2 keyword arguments (3 given)'),
    (lambda: b'a'.rsplit(b',', 1, 2), 'rsplit() takes at most 2 arguments (3 given)'),
    (lambda: b'a'.rsplit(b',', 1, bogus=1), 'rsplit() takes at most 2 arguments (3 given)'),
    (lambda: b'a'.rsplit(sep=b',', maxsplit=1, bogus=1), 'rsplit() takes at most 2 keyword arguments (3 given)'),
    (lambda: b'a'.splitlines(True, False), 'splitlines() takes at most 1 argument (2 given)'),
    (lambda: b'a'.splitlines(True, bogus=1), 'splitlines() takes at most 1 argument (2 given)'),
    (lambda: b'a'.splitlines(True, keepends=False), 'splitlines() takes at most 1 argument (2 given)'),
    (lambda: b'a'.splitlines(keepends=True, bogus=1), 'splitlines() takes at most 1 keyword argument (2 given)'),
]:
    try:
        call()
        assert False, f'expected TypeError: {expected}'
    except TypeError as e:
        assert str(e) == expected, (str(e), expected)

# === Python: sorted() positional-arity wording (PyArg_UnpackTuple style) ===
# `builtin_sorted` manually checks the positional iterator length and
# emits CPython's `"sorted expected N argument(s), got M"` wording before
# the kwargs are even examined. Verify each direction: no args, too few
# (with kwargs that don't count), too many.
try:
    sorted()
    assert False, 'sorted() should require iterable'
except TypeError as e:
    assert str(e) == 'sorted expected 1 argument, got 0', f'py-arity-zero: {e}'

try:
    sorted([1], [2])
    assert False, 'sorted with two positionals should raise'
except TypeError as e:
    assert str(e) == 'sorted expected 1 argument, got 2', f'py-arity-two: {e}'

# Same arity error when the second value was meant as a key function —
# `key` is kw_only, so it can't fill the slot positionally.
try:
    sorted([3, 1, 2], int)
    assert False, 'sorted with positional key should raise'
except TypeError as e:
    assert str(e) == 'sorted expected 1 argument, got 2', f'py-arity-key-pos: {e}'

# Passing only kwargs (even the `iterable=` field name) hits the
# zero-positional arity branch *before* any kwarg parsing — confirms
# the positional check runs first.
try:
    sorted(iterable=[1, 2, 3])
    assert False, 'sorted iterable= only should raise on arity'
except TypeError as e:
    assert str(e) == 'sorted expected 1 argument, got 0', f'py-arity-iterable-kw: {e}'

# === Python: missing required (multiple positionals) ===
# map() has a CPython-specific bespoke message; Monty matches it via a
# pre-check in builtin_map before delegating to FromArgs.
try:
    map()
    assert False, 'map() should require args'
except TypeError as e:
    assert str(e) == 'map() must have at least two arguments.', f'py-missing-2: {e}'

try:
    map(int)
    assert False, 'map(fn) should require ≥2 args'
except TypeError as e:
    assert str(e) == 'map() must have at least two arguments.', f'py-missing-1: {e}'

# === def: copy() / deepcopy() arity and kwargs ===
# Both are pure-Python `def`s in CPython, so binding names the missing
# parameter and counts the optional ones in the too-many wording.
try:
    copy.copy()
    assert False, 'copy() with no args should raise'
except TypeError as e:
    assert str(e) == "copy() missing 1 required positional argument: 'x'"

try:
    copy.deepcopy()
    assert False, 'deepcopy() with no args should raise'
except TypeError as e:
    assert str(e) == "deepcopy() missing 1 required positional argument: 'x'"

try:
    copy.copy([], [])
    assert False, 'copy() with 2 positionals should raise'
except TypeError as e:
    assert str(e) == 'copy() takes 1 positional argument but 2 were given'

try:
    copy.deepcopy([], {}, None, 1)
    assert False, 'deepcopy() with 4 positionals should raise'
except TypeError as e:
    assert str(e) == 'deepcopy() takes from 1 to 2 positional arguments but 4 were given'

try:
    copy.copy(bogus=1)
    assert False, 'copy() with an unknown kwarg should raise'
except TypeError as e:
    assert str(e) == "copy() got an unexpected keyword argument 'bogus'"

try:
    copy.deepcopy([1], memo={}, bogus=2)
    assert False, 'deepcopy() with an unknown kwarg should raise'
except TypeError as e:
    assert str(e) == "deepcopy() got an unexpected keyword argument 'bogus'"

# =====================================================================
# === C style (`style = c` — anonymous "function" wording)           ===
# =====================================================================
#
# Used by `date()` (with `at_most_total`) and `datetime()` (whose
# positional-pivot wording is derived from its kw_only fields). Error
# wording uses CPython's PyArg_ParseTupleAndKeywords "function" literal.

# === C: unknown kwarg under at_most_total threshold (missing-required wins) ===
# 2 positional + 1 unknown kwarg = total 3, max 3 → at_most_total
# does not fire; the binder treats unknown kwargs as *leftovers* for the
# C families, raised only after every missing/conversion error (matching
# CPython's `PyArg_ParseTupleAndKeywords` final sweep).
try:
    datetime.date(2024, 1, foo=1)
    assert False, 'date unknown kwarg under at_most_total should raise'
except TypeError as e:
    assert str(e) == "date() missing required argument 'day' (pos 3)", f'c-unknown-kw: {e}'

# === C: unknown kwarg with all required filled (unknown wins after missing check passes) ===
try:
    datetime.date(2024, day=3, month=2, foo=1)
    assert False, 'date with extra unknown should raise'
except TypeError as e:
    # 1 pos + 3 kwargs = 4 total > 3 max → at_most_total fires first.
    assert str(e) == 'date() takes at most 3 arguments (4 given)', f'c-atmost-total-precheck: {e}'

try:
    datetime.date(2024, day=3, month=2)
    assert datetime.date(2024, day=3, month=2).day == 3
except TypeError as e:
    assert False, f'unexpected error: {e}'

# === C: pos/kw conflict ===
try:
    datetime.datetime(2024, 1, 1, year=2025)
    assert False, 'datetime year pos+kw should raise'
except TypeError as e:
    assert str(e) == "argument for datetime() given by name ('year') and position (1)", f'c-pos-kw: {e}'

# === C: missing required positional ===
try:
    datetime.date(2024)
    assert False, 'date with 1 positional should raise missing'
except TypeError as e:
    assert str(e) == "date() missing required argument 'month' (pos 2)", f'c-missing: {e}'

# === C: too-many total (at_most_total — date) ===
try:
    datetime.date(2024, 1, 1, 1)
    assert False, 'date 4 positional should raise'
except TypeError as e:
    assert str(e) == 'date() takes at most 3 arguments (4 given)', f'c-atmost-total-pos: {e}'

try:
    datetime.date(2024, 1, 1, year=2025)
    assert False, 'date 3pos + dup-kwarg should pre-count to too-many'
except TypeError as e:
    assert str(e) == 'date() takes at most 3 arguments (4 given)', f'c-atmost-total-kwconflict: {e}'

# === C: too-many positional (kw_only-derived pivot — datetime) ===
# CPython's `datetime` constructor has 8 positional-or-keyword slots plus
# the keyword-only `fold` field (max_total = 9). The error wording pivots
# on whether the supplied count *could* still have fit in the kw-only tail:
# - 9 args: extras could fit fold → "8 positional arguments (9 given)"
# - 10+   : no slot of any kind   → "9 arguments (N given)" (drops
#                                    "positional", uses max_total = 9)
# The pivot is implemented by `type_error_c_at_most_positional_or_total`.
try:
    datetime.datetime(1, 2, 3, 4, 5, 6, 7, 8, 9)
    assert False, 'datetime 9 positional should raise'
except TypeError as e:
    assert str(e) == 'datetime() takes at most 8 positional arguments (9 given)', f'c-atmost-positional: {e}'

# Regression: the per-arg tail used to report `__pos_count + 1`, missing
# both the remaining unconsumed positionals *and* any supplied kwargs.
# With 11 args the count must be 11, and the wording must drop "positional"
# because 11 > max_total (= 9).
try:
    datetime.datetime(1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11)
    assert False, 'datetime 11 positional should raise'
except TypeError as e:
    assert str(e) == 'datetime() takes at most 9 arguments (11 given)', f'c-atmost-positional-many: {e}'

# Same pivot reached via a kwarg counting toward the total: 9 positionals
# + 1 kwarg = 10 args > max_total (= 9), so "9 arguments (10 given)".
try:
    datetime.datetime(1, 2, 3, 4, 5, 6, 7, 8, 9, fold=0)
    assert False, 'datetime 9 positional + fold kwarg should raise'
except TypeError as e:
    assert str(e) == 'datetime() takes at most 9 arguments (10 given)', f'c-atmost-positional-kw: {e}'

# === Python: too-many positional with >1 extra (count must include remaining iter) ===
try:
    'a'.replace('b', 'c', 1, 2, 3)
    assert False, 'str.replace 5 positional should raise'
except TypeError as e:
    assert str(e) == 'replace() takes at most 3 arguments (5 given)', f'py-atmost-pos-many: {e}'

# =====================================================================
# === NamedC style (`style = c_named` — embeds the type's name)      ===
# =====================================================================
#
# Used by `str`, `bytes`, `timezone` (the latter with `at_most_total`).

# === NamedC: unknown kwarg ===
try:
    str(wrong=42)
    assert False, 'str unknown kwarg should raise'
except TypeError as e:
    assert str(e) == "str() got an unexpected keyword argument 'wrong'", f'named-unknown-kw-str: {e}'

try:
    bytes(wrong=3)
    assert False, 'bytes unknown kwarg should raise'
except TypeError as e:
    assert str(e) == "bytes() got an unexpected keyword argument 'wrong'", f'named-unknown-kw-bytes: {e}'

try:
    datetime.timezone(datetime.timedelta(0), bogus=1)
    assert False, 'timezone unknown kwarg should raise'
except TypeError as e:
    assert str(e) == "timezone() got an unexpected keyword argument 'bogus'", f'named-unknown-kw-tz: {e}'

# === NamedC: pos/kw conflict ===
try:
    str(42, object=42)
    assert False, 'str pos+kw should raise'
except TypeError as e:
    assert str(e) == "argument for str() given by name ('object') and position (1)", f'named-pos-kw-str: {e}'

try:
    bytes(3, source=3)
    assert False, 'bytes pos+kw should raise'
except TypeError as e:
    assert str(e) == "argument for bytes() given by name ('source') and position (1)", f'named-pos-kw-bytes: {e}'

try:
    datetime.timezone(datetime.timedelta(0), offset=datetime.timedelta(0))
    assert False, 'timezone pos+kw should raise'
except TypeError as e:
    assert str(e) == "argument for timezone() given by name ('offset') and position (1)", f'named-pos-kw-tz: {e}'

# === NamedC: missing required positional ===
try:
    datetime.timezone()
    assert False, 'timezone() should raise missing offset'
except TypeError as e:
    assert str(e) == "timezone() missing required argument 'offset' (pos 1)", f'named-missing: {e}'

# === NamedC: at_most_total (timezone) ===
try:
    datetime.timezone(datetime.timedelta(0), 'A', name='B')
    assert False, 'timezone 3 args should raise via at_most_total'
except TypeError as e:
    assert str(e) == 'timezone() takes at most 2 arguments (3 given)', f'named-atmost-total: {e}'

# =====================================================================
# === Cross-cutting (independent of error_style)                     ===
# =====================================================================

# === Non-string kwarg key (any style — emitted by macro's key extraction) ===
# Python rejects non-string keys before the call reaches the function, so
# the macro's defensive check rarely fires from pure Python. Both engines
# raise the same wording.
try:
    'a'.replace(**{1: 'x'})
    assert False, 'non-string kwarg key should raise'
except TypeError as e:
    assert str(e) == 'keywords must be strings', f'nonstring-key: {e}'

# === Duplicate kw_only kwarg via ** unpacking ===
# Like `list.sort` above, but on a `print()` (Python style with
# varargs + kw_only). Python's call machinery intercepts this before
# the macro sees it.
try:
    print('a', sep=',', **{'sep': '.'})
    assert False, 'print duplicate sep should raise'
except TypeError as e:
    assert str(e) == "print() got multiple values for keyword argument 'sep'", f'cross-dup-kw-only: {e}'

if is_monty:

    async def foo():
        return 1

    try:
        asyncio.gather(foo(), foo(), xxx=True)
        assert False, 'gather with kwarg should raise'
    except NotImplementedError as e:
        assert str(e) == 'gather() does not yet support keyword arguments'

# =====================================================================
# === Binding vs conversion ordering (per style family)              ===
# =====================================================================
# The binder separates *binding* (arity, kwarg dispatch, conflicts,
# unknown kwargs) from *conversion*. The clinic family binds fully before
# any converter runs; the C families interleave missing errors with
# conversion parameter-by-parameter and report leftover kwargs
# (conflicts before unknowns) last. Every message below is CPython-exact.

# === clinic: unknown kwarg beats a bad-type positional ===
try:
    'a'.encode(42, bogus=1)
    assert False, 'encode bad type + unknown kwarg should raise on the kwarg'
except TypeError as e:
    assert str(e) == "encode() got an unexpected keyword argument 'bogus'", f'clinic-unknown-vs-type: {e}'

# === clinic: pos/kw conflict beats a bad-type positional ===
try:
    'a'.encode(42, encoding='x')
    assert False, 'encode bad type + conflict should raise the conflict'
except TypeError as e:
    assert str(e) == "argument for encode() given by name ('encoding') and position (1)", f'clinic-conflict: {e}'

# === clinic: total pre-count beats a bad-type positional (encode/decode at_most_total) ===
try:
    'a'.encode(42, 'x', 'y')
    assert False, 'encode 3 positional should raise arity'
except TypeError as e:
    assert str(e) == 'encode() takes at most 2 arguments (3 given)', f'clinic-atmost-pos: {e}'

try:
    'a'.encode('utf-8', 'strict', bogus=1)
    assert False, 'encode 2 pos + kwarg should pre-count to too-many'
except TypeError as e:
    assert str(e) == 'encode() takes at most 2 arguments (3 given)', f'clinic-atmost-total: {e}'

try:
    b'a'.decode('utf-8', 'strict', bogus=1)
    assert False, 'decode 2 pos + kwarg should pre-count to too-many'
except TypeError as e:
    assert str(e) == 'decode() takes at most 2 arguments (3 given)', f'clinic-atmost-total-decode: {e}'

# === date: missing arguments beat conversions and conflicts ===
try:
    datetime.date('x', year=1)
    assert False, 'date bad type + conflict should report the missing month'
except TypeError as e:
    assert str(e) == "date() missing required argument 'month' (pos 2)", f'c-convert-vs-conflict: {e}'

# === datetime: a later positional/keyword conflict beats conversion ===
try:
    datetime.datetime('x', 1, 1, 4, hour=5)
    assert False, 'datetime bad year + hour conflict should report the conflict'
except TypeError as e:
    assert str(e) == "argument for datetime() given by name ('hour') and position (4)", (
        f'c-convert-vs-later-conflict: {e}'
    )

# === C: kwarg values convert at their parameter position ===
try:
    datetime.date(2024, month='x', day=1)
    assert False, 'date bad-type month kwarg should raise at param 2'
except TypeError as e:
    assert str(e) == "'str' object cannot be interpreted as an integer", f'c-kwarg-convert: {e}'

# ... but a missing earlier param wins over a later kwarg conversion.
try:
    datetime.date(month='x')
    assert False, 'date missing year should beat month conversion'
except TypeError as e:
    assert str(e) == "date() missing required argument 'year' (pos 1)", f'c-missing-vs-kwarg-convert: {e}'

# === C: leftover conflict beats leftover unknown kwarg (either order) ===
try:
    datetime.datetime(2024, 1, 1, bogus=6, year=5)
    assert False, 'datetime conflict + unknown should raise the conflict'
except TypeError as e:
    assert str(e) == "argument for datetime() given by name ('year') and position (1)", f'c-conflict-vs-unknown: {e}'

# === C: among several conflicts the earliest parameter is reported ===
try:
    datetime.datetime(2024, 1, 1, day=1, month=2)
    assert False, 'datetime double conflict should report month'
except TypeError as e:
    assert str(e) == "argument for datetime() given by name ('month') and position (2)", f'c-earliest-conflict: {e}'

# =====================================================================
# === Unpack style (`style = unpack` — positional-only, no keywords) ===
# =====================================================================

# === unpack: any keyword is rejected wholesale, before arity ===
try:
    next(iter([]), 1, 2, bogus=1)
    assert False, 'next with kwargs should raise no-keyword error'
except TypeError as e:
    assert str(e) == 'next() takes no keyword arguments'

try:
    reversed(sequence=[1])
    assert False, 'reversed with kwargs should raise no-keyword error'
except TypeError as e:
    assert str(e) == 'reversed() takes no keyword arguments'

try:
    unicodedata.name('a', bogus=1)
    assert False, 'unicodedata.name with kwargs should raise no-keyword error'
except TypeError as e:
    # `kwarg_error_name` qualifies the module function like CPython does.
    assert str(e) == 'unicodedata.name() takes no keyword arguments'

# === unpack: exact arity (min == max collapses the wording) ===
try:
    reversed([1], [2])
    assert False, 'reversed with 2 args should raise'
except TypeError as e:
    assert str(e) == 'reversed expected 1 argument, got 2'

# =====================================================================
# === Newly bound builtins: sum (clinic), round (c_named)            ===
# =====================================================================

# === sum: positional-only iterable cannot be passed by keyword ===
try:
    sum(iterable=[1])
    assert False, 'sum(iterable=...) should raise'
except TypeError as e:
    assert str(e) == 'sum() takes at least 1 positional argument (0 given)'

# === sum: at_most_total pre-count ===
try:
    sum([1], 1, 1)
    assert False, 'sum with 3 args should raise'
except TypeError as e:
    assert str(e) == 'sum() takes at most 2 arguments (3 given)'

# === sum: unknown kwarg ===
try:
    sum([1], bogus=1)
    assert False, 'sum with unknown kwarg should raise'
except TypeError as e:
    assert str(e) == "sum() got an unexpected keyword argument 'bogus'"

# === round: c_named missing required argument ===
try:
    round()
    assert False, 'round() should raise'
except TypeError as e:
    assert str(e) == "round() missing required argument 'number' (pos 1)"

try:
    round(ndigits=1)
    assert False, 'round(ndigits=1) should raise'
except TypeError as e:
    assert str(e) == "round() missing required argument 'number' (pos 1)"

# === round: at_most_total pre-count ===
try:
    round(1, 2, 3)
    assert False, 'round with 3 args should raise'
except TypeError as e:
    assert str(e) == 'round() takes at most 2 arguments (3 given)'

# === round: unknown kwarg ===
try:
    round(1, bogus=2)
    assert False, 'round with unknown kwarg should raise'
except TypeError as e:
    assert str(e) == "round() got an unexpected keyword argument 'bogus'"

# =====================================================================
# === enumerate — CPython's hand-written vectorcall parser           ===
# =====================================================================
# CPython special-cases enumerate's argument parsing (enumobject.c
# `enumerate_vectorcall`), so its errors match no parser family; Monty
# mirrors that parser exactly, quirks included.

try:
    enumerate()
    assert False, 'enumerate() should raise'
except TypeError as e:
    assert str(e) == "enumerate() missing required argument 'iterable'"

# Quirk: any unrecognised zero-positional keyword shape reports the missing
# iterable — even when `iterable=` was actually passed.
try:
    enumerate(start=1, bogus=1, iterable=[1])
    assert False, 'enumerate 3-kwarg form should raise'
except TypeError as e:
    assert str(e) == "enumerate() missing required argument 'iterable'"

# Quirk: keyword names are validated positionally against the accepted
# shapes, so a lone `start=` reports 'start' as invalid.
try:
    enumerate(start=1)
    assert False, 'enumerate(start=1) should raise'
except TypeError as e:
    assert str(e) == "'start' is an invalid keyword argument for enumerate()"

try:
    enumerate([1], iterable=[2])
    assert False, 'enumerate positional + iterable= should raise'
except TypeError as e:
    assert str(e) == "'iterable' is an invalid keyword argument for enumerate()"

try:
    enumerate([1], bogus=1)
    assert False, 'enumerate with unknown kwarg should raise'
except TypeError as e:
    assert str(e) == "'bogus' is an invalid keyword argument for enumerate()"

# Total pre-count fires whenever at least one positional is present.
try:
    enumerate([1], 0, 0)
    assert False, 'enumerate with 3 positionals should raise'
except TypeError as e:
    assert str(e) == 'enumerate() takes at most 2 arguments (3 given)'

try:
    enumerate([1], bogus=1, worse=2)
    assert False, 'enumerate 1-pos 2-kwarg should raise'
except TypeError as e:
    assert str(e) == 'enumerate() takes at most 2 arguments (3 given)'

# === unpack: arity wording (`{name} expected …`, no parentheses) ===
try:
    next()
    assert False, 'next() should raise'
except TypeError as e:
    assert str(e) == 'next expected at least 1 argument, got 0'

try:
    next(iter([]), 1, 2)
    assert False, 'next with 3 args should raise'
except TypeError as e:
    assert str(e) == 'next expected at most 2 arguments, got 3'

try:
    reversed()
    assert False, 'reversed() should raise'
except TypeError as e:
    assert str(e) == 'reversed expected 1 argument, got 0'

# === sum: body type-check reachable through the keyword path ===
try:
    sum([1], start='x')
    assert False, 'sum string start= should raise'
except TypeError as e:
    assert str(e) == "sum() can't sum strings [use ''.join(seq) instead]"

# === enumerate: lone unknown keyword ===
try:
    enumerate(bogus=1)
    assert False, 'enumerate(bogus=1) should raise'
except TypeError as e:
    assert str(e) == "'bogus' is an invalid keyword argument for enumerate()"

# === enumerate: two-kwarg form, each rejection branch ===
# swapped order (start first) with a bad second name
try:
    enumerate(start=1, bogus=2)
    assert False, 'enumerate(start=, bogus=) should raise'
except TypeError as e:
    assert str(e) == "'bogus' is an invalid keyword argument for enumerate()"

# unswapped order with a bad first name
try:
    enumerate(bogus=2, start=1)
    assert False, 'enumerate(bogus=, start=) should raise'
except TypeError as e:
    assert str(e) == "'bogus' is an invalid keyword argument for enumerate()"

# unswapped order with a good first and bad second name
try:
    enumerate(iterable=[1], bogus=1)
    assert False, 'enumerate(iterable=, bogus=) should raise'
except TypeError as e:
    assert str(e) == "'bogus' is an invalid keyword argument for enumerate()"

# === enumerate: non-string keys reach its hand-written key check ===
try:
    enumerate([1], **{1: 2})
    assert False, 'enumerate non-string key should raise'
except TypeError as e:
    assert str(e) == 'keywords must be strings'

try:
    enumerate(**{1: 2})
    assert False, 'enumerate lone non-string key should raise'
except TypeError as e:
    assert str(e) == 'keywords must be strings'

# =====================================================================
# === def style: the base64 module (pure-Python defs in CPython) ===
# =====================================================================

try:
    base64.b64encode()
    assert False, 'b64encode() with no args should raise'
except TypeError as e:
    assert str(e) == "b64encode() missing 1 required positional argument: 's'"

try:
    base64.b64encode(b'a', b'-_', 1)
    assert False, 'b64encode() with 3 positionals should raise'
except TypeError as e:
    assert str(e) == 'b64encode() takes from 1 to 2 positional arguments but 3 were given'

try:
    base64.b64encode(b'a', bogus=1)
    assert False, 'b64encode() with unknown kwarg should raise'
except TypeError as e:
    assert str(e) == "b64encode() got an unexpected keyword argument 'bogus'"

try:
    base64.b64decode(b'a', b'-_', True, 9)
    assert False, 'b64decode() with 4 positionals should raise'
except TypeError as e:
    assert str(e) == 'b64decode() takes from 1 to 3 positional arguments but 4 were given'

try:
    base64.b64decode(b'a', s=b'x')
    assert False, 'b64decode() with a duplicated first argument should raise'
except TypeError as e:
    assert str(e) == "b64decode() got multiple values for argument 's'"

# single-parameter functions report the fixed-arity form, not a range
try:
    base64.encodebytes(b'a', b'b')
    assert False, 'encodebytes() with 2 positionals should raise'
except TypeError as e:
    assert str(e) == 'encodebytes() takes 1 positional argument but 2 were given'

try:
    base64.b32decode()
    assert False, 'b32decode() with no args should raise'
except TypeError as e:
    assert str(e) == "b32decode() missing 1 required positional argument: 's'"

# keyword-only parameters do not widen the positional maximum, and supplying
# any of them changes how the overflow counts what it was given
try:
    base64.a85encode(b'a', True)
    assert False, 'a85encode() with 2 positionals should raise'
except TypeError as e:
    assert str(e) == 'a85encode() takes 1 positional argument but 2 were given'

try:
    base64.a85encode(b'a', True, foldspaces=True)
    assert False, 'a85encode() with 2 positionals and a keyword should raise'
except TypeError as e:
    assert str(e) == (
        'a85encode() takes 1 positional argument but 2 positional arguments (and 1 keyword-only argument) were given'
    )

# === Decimal: shared C signatures report the actual method name ===
if is_monty or type(Decimal.__new__).__name__ != 'function':
    d = Decimal(1)
    for call, expected in [
        (lambda: d.compare_total(extra=1), "compare_total() missing required argument 'other' (pos 1)"),
        (lambda: d.max(1, other=2), "argument for max() given by name ('other') and position (1)"),
        (lambda: d.min(1, None, extra=1), 'min() takes at most 2 arguments (3 given)'),
        (lambda: d.sqrt(extra=1), "sqrt() got an unexpected keyword argument 'extra'"),
        (lambda: d.exp(context=None, extra=1), 'exp() takes at most 1 keyword argument (2 given)'),
        (
            lambda: d.to_integral(None, rounding=None),
            "argument for to_integral() given by name ('rounding') and position (1)",
        ),
        (lambda: d.to_integral_exact(extra=1), "to_integral_exact() got an unexpected keyword argument 'extra'"),
        (lambda: d.to_integral_value(None, None, None), 'to_integral_value() takes at most 2 arguments (3 given)'),
    ]:
        try:
            call()
            assert False, 'expected a Decimal argument-binding error'
        except TypeError as e:
            assert str(e) == expected

# =====================================================================
# === binascii: the C parser families base64's pure Python delegates to ===
# =====================================================================

# === c_named + at_most_total: hexlify ===
try:
    binascii.hexlify()
    assert False, 'hexlify() with no args should raise'
except TypeError as e:
    assert str(e) == "hexlify() missing required argument 'data' (pos 1)"

try:
    binascii.hexlify(b'a', b'-', 1, 2)
    assert False, 'hexlify() with 4 positionals should raise'
except TypeError as e:
    assert str(e) == 'hexlify() takes at most 3 arguments (4 given)'

try:
    binascii.hexlify(b'a', bogus=1)
    assert False, 'hexlify() with unknown kwarg should raise'
except TypeError as e:
    assert str(e) == "hexlify() got an unexpected keyword argument 'bogus'"

# === c_named: a required positional-only slot before keyword-only ones
# reports the exact count in both directions, never a range ===
try:
    binascii.b2a_base64()
    assert False, 'b2a_base64() with no args should raise'
except TypeError as e:
    assert str(e) == 'b2a_base64() takes exactly 1 positional argument (0 given)'

try:
    binascii.b2a_base64(b'a', False)
    assert False, 'b2a_base64() with 2 positionals should raise'
except TypeError as e:
    assert str(e) == 'b2a_base64() takes exactly 1 positional argument (2 given)'

# `data` is positional-only, so naming it is an unfilled slot, not a conflict
try:
    binascii.b2a_base64(data=b'a')
    assert False, 'b2a_base64() with data as a keyword should raise'
except TypeError as e:
    assert str(e) == 'b2a_base64() takes exactly 1 positional argument (0 given)'

try:
    binascii.a2b_base64(b'YWJj', True)
    assert False, 'a2b_base64() with 2 positionals should raise'
except TypeError as e:
    assert str(e) == 'a2b_base64() takes exactly 1 positional argument (2 given)'

# === Clinic: keyword-only calls have zero positional arguments ===
try:
    binascii.unhexlify()
    assert False, 'unhexlify() with no args should raise'
except TypeError as e:
    assert str(e) == 'unhexlify() takes exactly 1 positional argument (0 given)'

try:
    binascii.unhexlify(b'ab', 1)
    assert False, 'unhexlify() with 2 positionals should raise'
except TypeError as e:
    assert str(e) == 'unhexlify() takes exactly 1 positional argument (2 given)'

try:
    binascii.unhexlify(data=b'ab')
    assert False, 'unhexlify() with a keyword should raise'
except TypeError as e:
    assert str(e) == 'unhexlify() takes exactly 1 positional argument (0 given)'

try:
    binascii.unhexlify(b'ab', data=b'cd')
    assert False, 'unhexlify() with one positional and an unknown keyword should raise'
except TypeError as e:
    assert str(e) == "unhexlify() got an unexpected keyword argument 'data'"

try:
    binascii.a2b_hex(b'ab', b'cd', data=b'ef')
    assert False, 'a2b_hex() should report total arity before considering the keyword'
except TypeError as e:
    assert str(e) == 'a2b_hex() takes at most 2 arguments (3 given)'

# === unpack: crc32's `{name} expected …` arity, kwargs rejected wholesale ===
try:
    binascii.crc32()
    assert False, 'crc32() with no args should raise'
except TypeError as e:
    assert str(e) == 'crc32 expected at least 1 argument, got 0'

try:
    binascii.crc32(b'a', 1, 2)
    assert False, 'crc32() with 3 positionals should raise'
except TypeError as e:
    assert str(e) == 'crc32 expected at most 2 arguments, got 3'

try:
    binascii.crc32(data=b'a')
    assert False, 'crc32() with a keyword should raise'
except TypeError as e:
    assert str(e) == 'binascii.crc32() takes no keyword arguments'

# === check_zero_args: keywords are reported before the positional count ===
# CPython's `PyArg_NoKeywords` runs first, so a lone keyword never reports
# `(0 given)`, and a keyword alongside positionals still wins.
try:
    datetime.date(2020, 1, 1).isoformat(timespec='minutes')
    assert False, 'isoformat(timespec=) should raise'
except TypeError as e:
    assert str(e) == 'date.isoformat() takes no keyword arguments'

try:
    datetime.date(2020, 1, 1).isoformat(1, bogus=2)
    assert False, 'isoformat(1, bogus=) should raise'
except TypeError as e:
    assert str(e) == 'date.isoformat() takes no keyword arguments'

try:
    datetime.date(2020, 1, 1).isoformat(1)
    assert False, 'isoformat(1) should raise'
except TypeError as e:
    assert str(e) == 'date.isoformat() takes no arguments (1 given)'


# === bisect: Clinic keyword-capable arguments and a keyword-only key ===
for f, name in [
    (bisect.bisect_left, 'bisect_left'),
    (bisect.bisect_right, 'bisect_right'),
    (bisect.insort_left, 'insort_left'),
    (bisect.insort_right, 'insort_right'),
]:
    cases = [
        ((), {}, TypeError, name + "() missing required argument 'a' (pos 1)"),
        (([],), {}, TypeError, name + "() missing required argument 'x' (pos 2)"),
        (([], 1, 0, None, None), {}, TypeError, name + '() takes at most 4 positional arguments (5 given)'),
        (([], 1), {'unknown': 1}, TypeError, name + "() got an unexpected keyword argument 'unknown'"),
        (([], 1), {'a': []}, TypeError, 'argument for ' + name + "() given by name ('a') and position (1)"),
        (([], 1), {'lo': 0.5, 'oops': 1}, TypeError, name + "() got an unexpected keyword argument 'oops'"),
        (([], 1, 0.5), {'lo': 2}, TypeError, 'argument for ' + name + "() given by name ('lo') and position (3)"),
    ]
    for args, kwargs, error, message in cases:
        try:
            f(*args, **kwargs)
            assert False, 'expected failure'
        except error as exc:
            assert str(exc) == message

# === 2-arg fast path error cleanup (refcount safety for heap-allocated objects) ===
# 1. Error on arg 1 while arg 2 is a freshly allocated heap object:
try:
    'hello'.replace(123, 'a' * 100)
    assert False, 'replace(non-str, str) should raise TypeError'
except TypeError as exc:
    assert str(exc) == 'replace() argument 1 must be str, not int'

# 2. Error on arg 2 while arg 1 was extracted into an owning field:
try:
    'hello'.replace('a' * 100, 123)
    assert False, 'replace(str, non-str) should raise TypeError'
except TypeError as exc:
    assert str(exc) == 'replace() argument 2 must be str, not int'

# 3. Positional argument count arity checks via fast-path / fallback:
try:
    'hello'.replace()
    assert False, 'replace() with 0 args should raise TypeError'
except TypeError as exc:
    assert str(exc) == 'replace() takes at least 2 positional arguments (0 given)'

try:
    'hello'.replace('a')
    assert False, 'replace() with 1 arg should raise TypeError'
except TypeError as exc:
    assert str(exc) == 'replace() takes at least 2 positional arguments (1 given)'

# 4. Overflow check for ssize_t count:
try:
    'a'.replace('a', 'b', 10**30)
    assert False, 'replace with oversized count should raise OverflowError'
except OverflowError as exc:
    assert str(exc) == 'Python int too large to convert to C ssize_t'

# 5. Invalid count type check (must keep plain __index__ integer wording):
try:
    'a'.replace('a', 'b', 'x')
    assert False, 'replace with non-int count should raise TypeError'
except TypeError as exc:
    assert str(exc) == "'str' object cannot be interpreted as an integer"

try:
    'a'.replace('a', 'b', count='x')
    assert False, 'replace with non-int count kwarg should raise TypeError'
except TypeError as exc:
    assert str(exc) == "'str' object cannot be interpreted as an integer"

# 6. Type name lookup on object without __index__ (preserves exact class name):
from collections import namedtuple

Point = namedtuple('Point', ['x', 'y'])
try:
    'a'.replace('a', 'b', Point(1, 2))
    assert False, 'replace with namedtuple count should raise TypeError'
except TypeError as exc:
    assert str(exc) == "'Point' object cannot be interpreted as an integer"

# 7. 32-bit boundary: count >= 2**31 must not overflow on 32-bit targets
assert 'a'.replace('a', 'b', 2**31) == 'b'
