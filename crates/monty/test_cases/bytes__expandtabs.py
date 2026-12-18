# === bytes.expandtabs() ===

# Default tabsize (8)
assert b'a\tb\tc'.expandtabs() == b'a       b       c'
assert b'\t'.expandtabs() == b'        '
assert b'1234567\t8'.expandtabs() == b'1234567 8'
assert b'12345678\t9'.expandtabs() == b'12345678        9'

# Custom positional and keyword tabsize
assert b'a\tb\tc'.expandtabs(4) == b'a   b   c'
assert b'a\tb\tc'.expandtabs(tabsize=4) == b'a   b   c'
assert b'a\tb\tc'.expandtabs(1) == b'a b c'
assert b'a\tb\tc'.expandtabs(10_000) == b'a' + b' ' * 9_999 + b'b' + b' ' * 9_999 + b'c'
# A single tab spans a full 64 KiB chunk and a short tail.
assert b'a\tb'.expandtabs(65_538) == b'a' + b' ' * 65_537 + b'b'
assert b'a\tb\tc'.expandtabs(True) == b'a b c'
assert b'a\tb\tc'.expandtabs(False) == b'abc'

# Zero and negative tabsize deletes tabs
assert b'a\tb\tc'.expandtabs(0) == b'abc'
assert b'a\tb\tc'.expandtabs(-1) == b'abc'
assert b'a\tb\tc'.expandtabs(-100) == b'abc'
assert b'a\tb\tc'.expandtabs(-(2**31)) == b'abc'

# Line breaks (\n and \r) reset column counter; other whitespace (\x0b, \x0c) does not
assert b'a\tb\n\tc'.expandtabs(4) == b'a   b\n    c'
assert b'a\tb\r\tc'.expandtabs(4) == b'a   b\r    c'
assert b'a\tb\r\n\tc'.expandtabs(4) == b'a   b\r\n    c'
assert b'a\x0b\t'.expandtabs(4) == b'a\x0b  '
assert b'a\x0c\t'.expandtabs(4) == b'a\x0c  '

# Empty, no-tab, and non-ASCII bytes
assert b''.expandtabs() == b''
assert b''.expandtabs(4) == b''
assert b'hello world'.expandtabs() == b'hello world'
assert b'\xff\xfe\t!'.expandtabs(4) == b'\xff\xfe  !'

# Heap-allocated bytes (non-interned)
dynamic = (b'ab' + b'\t' + b'cd').expandtabs(4)
assert dynamic == b'ab  cd'

# Custom __index__ object
classIdx = type('Idx', (), {'__index__': lambda self: 3})
assert b'a\tb'.expandtabs(classIdx()) == b'a  b'

# Unbound class method call
assert bytes.expandtabs(b'a\tb', 4) == b'a   b'

# === Error cases ===
try:
    b'a\tb'.expandtabs(1, 2)
    assert False, 'expected TypeError'
except TypeError as e:
    assert str(e) == 'expandtabs() takes at most 1 argument (2 given)'

try:
    b'a\tb'.expandtabs(4, tabsize=8)
    assert False, 'expected TypeError'
except TypeError as e:
    assert str(e) == 'expandtabs() takes at most 1 argument (2 given)'

try:
    b'a\tb'.expandtabs(bad=4)
    assert False, 'expected TypeError'
except TypeError as e:
    assert str(e) == "expandtabs() got an unexpected keyword argument 'bad'"

try:
    b'a\tb'.expandtabs('4')
    assert False, 'expected TypeError'
except TypeError as e:
    assert str(e) == "'str' object cannot be interpreted as an integer"

try:
    b'a\tb'.expandtabs(None)
    assert False, 'expected TypeError'
except TypeError as e:
    assert str(e) == "'NoneType' object cannot be interpreted as an integer"

try:
    b'a\tb'.expandtabs(1.5)
    assert False, 'expected TypeError'
except TypeError as e:
    assert str(e) == "'float' object cannot be interpreted as an integer"

try:
    b'a\tb'.expandtabs(2**31)
    assert False, 'expected OverflowError'
except OverflowError as e:
    assert str(e) == 'Python int too large to convert to C int'

try:
    b'a\tb'.expandtabs(-(2**31) - 1)
    assert False, 'expected OverflowError'
except OverflowError as e:
    assert str(e) == 'Python int too large to convert to C int'
