import io
import json
import sys
from collections import namedtuple
from datetime import date

# === indent edge cases ===
assert json.dumps([1, 2], indent=False) == '[\n1,\n2\n]'
assert json.dumps({'a': 1}, indent=False) == '{\n"a": 1\n}'
assert json.dumps([[1]], indent=True) == '[\n [\n  1\n ]\n]'
assert json.dumps([[1]], indent=-3) == '[\n[\n1\n]\n]'

# === empty containers with indent ===
assert json.dumps([], indent=2) == '[]'
assert json.dumps({}, indent=2) == '{}'
assert json.dumps((), indent=2) == '[]'

# === separators=None preserves indent-aware defaults ===
assert json.dumps({'a': [1, 2]}, indent=2, separators=None) == json.dumps({'a': [1, 2]}, indent=2)

# === separators as tuple ===
assert json.dumps({'a': 1}, separators=(',', ':')) == '{"a":1}'
assert json.dumps([1, 2], separators=(' , ', ' : ')) == '[1 , 2]'

# === separators as list ===
assert json.dumps({'a': 1}, separators=[',', ':']) == '{"a":1}'
Separators = namedtuple('Separators', 'item key')
assert json.dumps({'a': 1}, separators=Separators(',', ':')) == '{"a":1}'

# === indent with explicit separators ===
assert json.dumps({'a': 1}, indent=2, separators=(',', ': ')) == '{\n  "a": 1\n}'

# === nested structures with indent ===
assert json.dumps({'a': {'b': 1}}, indent=2) == '{\n  "a": {\n    "b": 1\n  }\n}'
assert json.dumps({'a': [1, 2], 'b': {'c': 3}}, indent=2) == (
    '{\n  "a": [\n    1,\n    2\n  ],\n  "b": {\n    "c": 3\n  }\n}'
)

# === empty inner containers with indent ===
assert json.dumps({'a': [], 'b': {}}, indent=2) == '{\n  "a": [],\n  "b": {}\n}'

# === deeply nested structures ===
assert json.dumps([[[[1]]]]) == '[[[[1]]]]'
assert json.dumps({'a': {'b': {'c': {'d': 1}}}}) == '{"a": {"b": {"c": {"d": 1}}}}'

# === named tuples encode as arrays ===
Point = namedtuple('Point', 'x y')
Empty = namedtuple('Empty', '')
assert json.dumps(Point(1, 'a')) == '[1, "a"]'
assert json.dumps({'p': [Point(1, Point(2, None))]}) == '{"p": [[1, [2, null]]]}'
assert json.dumps(Point(1, [2]), indent=1) == '[\n 1,\n [\n  2\n ]\n]'
assert json.dumps(Empty(), indent=2) == '[]'
# `default` sees an unencodable item, never the named tuple holding it
assert json.dumps(Point(1, {2}), default=sorted) == '[1, [2]]'
assert json.dumps(sys.version_info) == json.dumps(list(sys.version_info))
assert json.dumps(date(2024, 1, 1).isocalendar()) == '[2024, 1, 1]'
file = io.StringIO()
json.dump([Point(1, 2)], file)
assert file.getvalue() == '[[1, 2]]'

# === sort_keys with multiple keys ===
assert json.dumps({'c': 3, 'a': 1, 'b': 2}, sort_keys=True) == '{"a": 1, "b": 2, "c": 3}'
assert json.dumps({}, sort_keys=True) == '{}'
assert json.dumps({'z': 1}, sort_keys=True) == '{"z": 1}'

# === sort_keys with indent ===
assert json.dumps({'b': 1, 'a': 2}, sort_keys=True, indent=2) == ('{\n  "a": 2,\n  "b": 1\n}')


# === Truth-testing flags follows the selected encoder path ===
class Flag:
    def __init__(self, name, result, calls):
        self.name = name
        self.result = result
        self.calls = calls

    def __bool__(self):
        self.calls.append(self.name)
        return self.result


class BadFlag:
    def __bool__(self):
        raise ValueError('flag must not be tested')


calls = []
assert json.dumps('x', skipkeys=Flag('skip', True, calls), sort_keys=BadFlag(), allow_nan=BadFlag()) == '"x"'
assert calls == ['skip']

for value, expected in [('x', ['skip', 'ascii']), ({}, ['skip', 'ascii', 'sort', 'skip', 'nan'])]:
    calls = []
    json.dumps(
        value,
        skipkeys=Flag('skip', True, calls),
        ensure_ascii=Flag('ascii', True, calls),
        sort_keys=Flag('sort', False, calls),
        allow_nan=Flag('nan', True, calls),
    )
    assert calls == expected

file = io.StringIO()
json.dump({}, file, skipkeys=True, sort_keys=BadFlag(), allow_nan=BadFlag())
assert file.getvalue() == '{}'
file = io.StringIO()
json.dump({'x': 1}, file, skipkeys=True, indent=2, allow_nan=BadFlag())
assert file.getvalue() == '{\n  "x": 1\n}'

calls = []
file = io.StringIO()
json.dump(
    {(): 0, float('inf'): float('nan')},
    file,
    skipkeys=Flag('skip', True, calls),
    allow_nan=Flag('nan', True, calls),
    indent=2,
)
assert file.getvalue() == '{\n  "Infinity": NaN\n}'
assert calls == ['skip', 'skip', 'nan', 'nan']

# === multiple refs to same object (not circular) ===
shared = [1, 2]
assert json.dumps([shared, shared]) == '[[1, 2], [1, 2]]'

# === long integers beyond i64 range ===
big = 2**63 + 1
assert json.dumps(big) == '9223372036854775809'
assert json.dumps(-big) == '-9223372036854775809'

# === string escaping ===
assert json.dumps('') == '""'
assert json.dumps('\x7fé😀') == '"\\u007f\\u00e9\\ud83d\\ude00"'
assert json.dumps('a\\b') == '"a\\\\b"'
assert json.dumps('a"b') == '"a\\"b"'
assert json.dumps('\x01') == '"\\u0001"'
assert json.dumps('ascii😀"\\\x01z') == '"ascii\\ud83d\\ude00\\"\\\\\\u0001z"'
assert json.dumps('é😀猫', ensure_ascii=False) == '"é😀猫"'
assert json.dumps('é"😀\x7f猫', ensure_ascii=False) == '"é\\"😀\x7f猫"'

# === default= ===
# the callable sees each value no JSON type covers, and its result is encoded in place
assert json.dumps({'a': {1, 2}}, default=sorted) == '{"a": [1, 2]}'
assert json.dumps({1, 2}, default=str) == '"{1, 2}"'
assert json.dumps({1}, indent=2, default=lambda o: sorted(o)) == '[\n  1\n]'
assert json.dumps([len], default=repr) == '["<built-in function len>"]'
assert json.dumps({1}, default=lambda o: float('nan')) == 'NaN'
assert json.dumps('s', default=5) == '"s"'
assert json.dumps(1, default=lambda o: 1 / 0) == '1'


class _Thing:
    def __init__(self, name):
        self.name = name


assert json.dumps(_Thing('x'), default=lambda o: type(o).__name__) == '"_Thing"'
assert json.dumps({'k': _Thing('y')}, default=lambda o: {'name': o.name}, sort_keys=True) == '{"k": {"name": "y"}}'
# the replacement is encoded recursively, so it may itself need `default`
assert json.dumps([_Thing(_Thing('z'))], default=lambda o: o.name) == '["z"]'


class _Writer:
    def __init__(self):
        self.chunks = []

    def write(self, text):
        self.chunks.append(text)


_w = _Writer()
assert json.dump({1}, _w, default=sorted) is None
assert ''.join(_w.chunks) == '[1]'
