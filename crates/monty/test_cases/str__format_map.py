# === str.format_map(mapping) ===
from collections import Counter, defaultdict

# Basic dict substitution
assert '{a} {b}'.format_map({'a': 1, 'b': 'two'}) == '1 two'
assert 'hello'.format_map({}) == 'hello'
assert '{{a}} {a}'.format_map({'a': 42}) == '{a} 42'
assert '{a-b}'.format_map({'a-b': 7}) == '7'

# Conversions and format specs
assert '{x!s} {x!r} {x!a}'.format_map({'x': 'café'}) == "café 'café' 'caf\\xe9'"
assert '{x:>6}'.format_map({'x': 'hi'}) == '    hi'
assert '{x:{width}}'.format_map({'x': 'hi', 'width': 6}) == 'hi    '
assert '{x:{fill}>{width}}'.format_map({'x': 7, 'fill': '0', 'width': 4}) == '0007'

# Attribute and item access on mapped values
assert '{a[0]} {a[1]} {b[k]}'.format_map({'a': [10, 20], 'b': {'k': 99}}) == '10 20 99'
assert '{z.real} {z.imag}'.format_map({'z': 3 + 4j}) == '3.0 4.0'

# Non-dict mappings: defaultdict, Counter, and custom __getitem__
dd = defaultdict(lambda: 'N/A', {'known': 'yes'})
assert '{known} / {unknown}'.format_map(dd) == 'yes / N/A'

c = Counter({'apples': 3})
assert '{apples} {oranges}'.format_map(c) == '3 0'


class DynamicMap:
    def __getitem__(self, key):
        return f'[{key.upper()}]'


assert '{hello} {world}'.format_map(DynamicMap()) == '[HELLO] [WORLD]'

# No fields means mapping is not subscripted
assert 'literal only'.format_map(42) == 'literal only'
assert '{{escaped}}'.format_map(None) == '{escaped}'

# Unbound call via str.format_map
assert str.format_map('{a}', {'a': 'ok'}) == 'ok'

# === Error cases ===
for bad_fmt in ['{}', '{0}', '{1}', '{٠}', '{0.real}', '{0[x]}', '{[0]}', '{a:{}}', '{a:{0}}', '{a:{0:{}}}']:
    try:
        bad_fmt.format_map({'a': 'x', 'b': 'y', '0': 5, 0: 5})
        assert False, f'expected ValueError for {bad_fmt!r}'
    except ValueError as e:
        assert str(e) == 'Format string contains positional fields'

try:
    '{a:{b:{0}}}'.format_map({'a': 'x', 'b': 'y'})
    assert False, 'expected ValueError'
except ValueError as e:
    assert str(e) == 'Max string recursion exceeded'

try:
    '{999999999999999999999999999999999999}'.format_map({})
    assert False, 'expected ValueError'
except ValueError as e:
    assert str(e) == 'Too many decimal digits in format string'

try:
    '{missing}'.format_map({'a': 1})
    assert False, 'expected KeyError'
except KeyError as e:
    assert str(e) == "'missing'"

try:
    '{a}'.format_map(42)
    assert False, 'expected TypeError'
except TypeError as e:
    assert str(e) == "'int' object is not subscriptable"

try:
    '{a}'.format_map()
    assert False, 'expected TypeError'
except TypeError as e:
    assert str(e) == 'str.format_map() takes exactly one argument (0 given)'

try:
    '{a}'.format_map({}, {})
    assert False, 'expected TypeError'
except TypeError as e:
    assert str(e) == 'str.format_map() takes exactly one argument (2 given)'

try:
    '{a}'.format_map(mapping={})
    assert False, 'expected TypeError'
except TypeError as e:
    assert str(e) == 'str.format_map() takes no keyword arguments'

try:
    '{a}'.format_map({}, x=1)
    assert False, 'expected TypeError'
except TypeError as e:
    assert str(e) == 'str.format_map() takes no keyword arguments'
