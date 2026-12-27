import json
from collections import namedtuple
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
assert json.loads(bytearray(b'{"x":1}')) == {'x': 1}
assert json.loads(bytearray(b'\xef\xbb\xbf[1]')) == [1]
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

# === loads object_hook ===
assert json.loads('{}', object_hook=lambda d: ('empty', d)) == ('empty', {})
assert json.loads('{"a": 1, "a": 2}', object_hook=lambda d: list(d.items())) == [('a', 2)]
assert json.loads('{"a": 1}', object_hook=None) == {'a': 1}
assert json.loads('{"a": 1}', object_hook=lambda d: None) is None

seen_objects = []


def _record_object(d):
    seen_objects.append(dict(d))
    return {**d, 'x': 1}


assert json.loads('{"a": {"b": {}}}', object_hook=_record_object) == {
    'a': {'b': {'x': 1}, 'x': 1},
    'x': 1,
}
assert seen_objects == [{}, {'b': {'x': 1}}, {'a': {'b': {'x': 1}, 'x': 1}}]

# object_hook checks `is not None`, not truthiness
assert json.loads('1', object_hook=False) == 1
for bad_hook, type_name in [(False, 'bool'), (0, 'int'), ('', 'str')]:
    try:
        json.loads('{}', object_hook=bad_hook)
        assert False, 'expected TypeError'
    except TypeError as exc:
        assert str(exc) == f"'{type_name}' object is not callable"


# Error inside nested object_hook releases partial containers cleanly
def _fail_on_inner(d):
    if 'boom' in d:
        raise ValueError('object boom')
    return d


try:
    json.loads('{"keep": [1, "heap" , {"a": 2}], "bad": {"boom": 1}}', object_hook=_fail_on_inner)
    assert False, 'expected ValueError'
except ValueError as exc:
    assert str(exc) == 'object boom'

# Trailing data after a hooked root object still cleans up the hook's result
try:
    json.loads('{} extra', object_hook=lambda d: ['heap_result', d])
    assert False, 'expected JSONDecodeError'
except json.JSONDecodeError as exc:
    assert str(exc) == 'Extra data: line 1 column 4 (char 3)'


# Re-entrant json.loads inside object_hook (exercises string cache cleanup)
def _reentrant_hook(d):
    if 'nested_json' in d:
        return json.loads(d['nested_json'])
    return d


assert json.loads(
    '{"nested_json": "{\\"reentrant_sixteen_bytes\\": \\"another_cached_string_val\\"}"}',
    object_hook=_reentrant_hook,
) == {'reentrant_sixteen_bytes': 'another_cached_string_val'}

# === loads array_hook ===
assert json.loads('[]', array_hook=tuple) == ()
assert json.loads('[1, 2, 3]', array_hook=tuple) == (1, 2, 3)
assert json.loads('[[1], [2, [3]]]', array_hook=tuple) == ((1,), (2, (3,)))
assert json.loads('[1, 2]', array_hook=None) == [1, 2]
assert json.loads('[1, 2]', array_hook=lambda xs: None) is None

# Combined object_hook, array_hook, and number/constant hooks
combined = json.loads(
    '{"items": [[1, 1.5], [2, NaN]]}',
    object_hook=lambda d: ('obj', d),
    array_hook=tuple,
    parse_int=lambda s: int(s) * 10,
    parse_float=Decimal,
    parse_constant=str.lower,
)
assert combined == ('obj', {'items': ((10, Decimal('1.5')), (20, 'nan'))})

# array_hook checks `is not None`, not truthiness
assert json.loads('1', array_hook=False) == 1
try:
    json.loads('[]', array_hook=0)
    assert False, 'expected TypeError'
except TypeError as exc:
    assert str(exc) == "'int' object is not callable"


# Error inside nested array_hook releases partial containers cleanly
def _fail_on_array(xs):
    if xs == [2]:
        raise RuntimeError('array boom')
    return tuple(xs)


try:
    json.loads('{"a": [[1], [2]]}', array_hook=_fail_on_array)
    assert False, 'expected RuntimeError'
except RuntimeError as exc:
    assert str(exc) == 'array boom'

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

Box = namedtuple('Box', 'items')
boxed = Box([])
boxed.items.append(boxed)
try:
    json.dumps(boxed)
    assert False, 'circular reference through a named tuple should raise ValueError'
except ValueError as exc:
    assert str(exc) == 'Circular reference detected'
