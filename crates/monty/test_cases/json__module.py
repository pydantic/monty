import json
from decimal import Decimal

# === loads basics ===
assert json.loads('null') is None
assert json.loads('true') is True
assert json.loads('false') is False
assert json.loads('"hello"') == 'hello'
assert json.loads('[1, 2, 3]') == [1, 2, 3]
assert json.loads('{"a": 1, "b": [true, null]}') == {
    'a': 1,
    'b': [True, None],
}

# === loads bytes and unicode ===
assert json.loads(b'{"a":[1,true,null]}') == {'a': [1, True, None]}
assert json.loads(b'1.5') == 1.5
assert json.loads(b'"hello"') == 'hello'
assert json.loads(b'[1, 2, 3]') == [1, 2, 3]
assert json.loads(b'true') is True
assert json.loads(b'false') is False
assert json.loads(b'null') is None
assert json.loads('{"a": 1, "a": 2}') == {'a': 2}

# === loads numeric hooks ===
prices = json.loads('{"a": 1.10, "b": [2.50, 3], "c": NaN}', parse_float=Decimal)
assert prices['a'] == Decimal('1.10')
assert str(prices['a']) == '1.10'
assert prices['b'] == [Decimal('2.50'), 3]
assert prices['c'] != prices['c'], 'NaN goes to parse_constant, not parse_float'
assert json.loads('[1, 2.5]', parse_int=str) == ['1', 2.5]
assert json.loads('[1e3, -0.5]', parse_float=str, parse_int=float) == ['1e3', '-0.5']
assert json.loads('10', parse_int=Decimal) == Decimal(10)
assert json.loads('[1, 2.5, {"special": -Infinity}, true, null]', parse_int=str, parse_constant=str.lower) == [
    '1',
    2.5,
    {'special': '-infinity'},
    True,
    None,
]
assert json.loads('[1, 2.5, Infinity]', parse_int=0, parse_float=False, parse_constant=0) == [1, 2.5, float('inf')]
try:
    json.loads('1.5', parse_float=int)
    assert False, 'expected ValueError'
except ValueError as exc:
    assert str(exc) == "invalid literal for int() with base 10: '1.5'"

# === dumps basics ===
assert json.dumps(None) == 'null'
assert json.dumps(True) == 'true'
assert json.dumps(False) == 'false'
assert json.dumps(123) == '123'
assert json.dumps(1.0) == '1.0'
assert json.dumps(1.5) == '1.5'
assert json.dumps('hello') == '"hello"'
assert json.dumps([]) == '[]'
assert json.dumps([1, 2, 3]) == '[1, 2, 3]'
assert json.dumps({'a': 1}) == '{"a": 1}'
assert json.dumps((1, 2, 3)) == '[1, 2, 3]'

# === dumps formatting ===
assert json.dumps({'b': 1, 'a': 2}, sort_keys=True) == ('{"a": 2, "b": 1}')
assert json.dumps({'a': [1, 2]}, indent=2) == ('{\n  "a": [\n    1,\n    2\n  ]\n}')
assert json.dumps({'a': [1, 2]}, indent='--') == ('{\n--"a": [\n----1,\n----2\n--]\n}')

# === dumps float formatting ===
assert json.dumps(float('nan')) == 'NaN'
assert json.dumps(float('inf')) == ('Infinity')
assert json.dumps(float('-inf')) == ('-Infinity')
assert json.dumps([2**50 + 0.25, {2**47 + 0.125: 1}]) == '[1125899906842624.2, {"140737488355328.12": 1}]'

# === roundtrip ===
data = {'a': [1, 2.5, True, None, 'x', {'b': [3]}]}
assert json.loads(json.dumps(data)) == data

# === JSONDecodeError subclassing ===
try:
    json.loads('{]')
    assert False, 'invalid JSON should raise JSONDecodeError'
except json.JSONDecodeError as exc:
    assert str(exc) == 'Expecting property name enclosed in double quotes: line 1 column 2 (char 1)'

caught_value_error = False
try:
    json.loads('{]')
except ValueError:
    caught_value_error = True
assert caught_value_error

# === dumps error handling ===
try:
    json.dumps(float('nan'), allow_nan=False)
    assert False, 'allow_nan=False should reject NaN'
except ValueError as exc:
    assert str(exc) == 'Out of range float values are not JSON compliant: nan'

try:
    json.dumps({1})
    assert False, 'set should not be JSON serializable'
except TypeError as exc:
    assert str(exc) == 'Object of type set is not JSON serializable'

try:
    json.loads(1, parse_constant=NotImplemented)
    assert False, 'loads(int) should reject the input before checking the hook'
except TypeError as exc:
    assert str(exc) == 'the JSON object must be str, bytes or bytearray, not int'

# === circular reference detection ===
circular = []
circular.append(circular)
try:
    json.dumps(circular)
    assert False, 'circular reference should raise ValueError'
except ValueError as exc:
    assert str(exc) == 'Circular reference detected'

# === Reentrant loads from a numeric hook ===
inner_results = []


def reentrant_hook(text):
    inner_results.append(json.loads('["a string between sixteen and sixty-four bytes"]'))
    return int(text) + 100


result = json.loads('{"an outer key longer than sixteen": [1, 2]}', parse_int=reentrant_hook)
assert result == {'an outer key longer than sixteen': [101, 102]}
assert inner_results == [
    ['a string between sixteen and sixty-four bytes'],
    ['a string between sixteen and sixty-four bytes'],
]


def raising_hook(text):
    reentrant_hook(text)
    raise ValueError('hook failed')


try:
    json.loads('{"an outer key longer than sixteen": [1]}', parse_int=raising_hook)
    assert False, 'expected ValueError'
except ValueError as exc:
    assert str(exc) == 'hook failed'
