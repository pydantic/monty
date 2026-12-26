import sys


def check_repetition_overflow(exc):
    expected = "cannot fit 'int' into an index-sized integer"
    if sys.platform == 'monty':
        assert str(exc) == expected
    else:
        # CPython's specialized repetition can report C ssize_t overflow instead.
        assert str(exc) in (expected, 'Python int too large to convert to C ssize_t')


# === Interned and computed operands ===
for left in [b'\x00\x80\xff', b''.join([b'\x00', b'\x80\xff'])]:
    for right in [b'ab', b''.join([b'a', b'b'])]:
        assert left + right == b'\x00\x80\xffab'
    assert left + left == b'\x00\x80\xff\x00\x80\xff'
    assert left + b'' == b'\x00\x80\xff'
    assert b'' + left == b'\x00\x80\xff'
    assert left[0] == 0
    assert left[-1] == 255
    assert left[True] == 128
    assert left[1:] == b'\x80\xff'
    assert left[::-1] == b'\xff\x80\x00'
    assert left[::2] == b'\x00\xff'
    assert left[20:] == b''
    assert hash(left) == hash(b'\x00\x80\xff')
    assert {left: 1}[b'\x00\x80\xff'] == 1
    assert {b'\x00\x80\xff': 1}[left] == 1
    assert len(left) == 3
    assert bool(left) is True
    assert len(left[20:]) == 0
    assert bool(left[20:]) is False
    assert repr(left) == "b'\\x00\\x80\\xff'"
    assert repr([left, left]) == "[b'\\x00\\x80\\xff', b'\\x00\\x80\\xff']"
    assert b'' in left
    assert left in left
    assert 128 in left
    assert False in left
    assert 1 not in left
    for probe in [b'\x80\xff', b''.join([b'\x80', b'\xff'])]:
        assert probe in left
    for count, expected in [
        (-2, b''),
        (0, b''),
        (False, b''),
        (1, b'\x00\x80\xff'),
        (True, b'\x00\x80\xff'),
        (2, b'\x00\x80\xff\x00\x80\xff'),
    ]:
        assert left * count == expected
        assert count * left == expected
        repeated = left
        repeated *= count
        assert repeated == expected
    try:
        left * 2**62
        assert False, 'expected left * 2**62 to raise'
    except OverflowError as exc:
        assert str(exc) == 'repeated bytes are too long'
    for count in (2**63, -(2**70), 2**100):
        try:
            left * count
            assert False, 'expected an oversized repetition count to raise'
        except OverflowError as exc:
            check_repetition_overflow(exc)
    try:
        'a' in left
        assert False, 'expected a string probe to raise'
    except TypeError as exc:
        assert str(exc) == "a bytes-like object is required, not 'str'"
    try:
        256 in left
        assert False, 'expected an out-of-range byte probe to raise'
    except ValueError as exc:
        assert str(exc) == 'byte must be in range(0, 256)'
    try:
        2**100 * left
        assert False, 'expected an oversized reflected repetition count to raise'
    except OverflowError as exc:
        check_repetition_overflow(exc)
    try:
        left[3]
        assert False, 'expected bytes index out of range'
    except IndexError as exc:
        assert str(exc) == 'index out of range'
    try:
        left[::0]
        assert False, 'expected a zero slice step to raise'
    except ValueError as exc:
        assert str(exc) == 'slice step cannot be zero'

# === Iterator identity and consumption ===
for source in [b'abc', bytes([97, 98, 99])]:
    it = iter(source)
    assert iter(it) is it
    assert it != iter(source)
    assert next(it) == 97
    assert bytes(it) == b'bc'
    assert bytes(it) == b''

# === Bytes length ===
assert len(b'') == 0
assert len(b'hello') == 5

# === Bytes repr/str ===
assert repr(b'hello') == "b'hello'"
assert str(b'hello') == "b'hello'"

# === Various bytes repr cases ===
assert repr(b'') == "b''"
assert repr(b"it's") == 'b"it\'s"'
assert repr(b'l1\nl2') == "b'l1\\nl2'"
assert repr(b'col1\tcol2') == "b'col1\\tcol2'"
assert repr(b'\x00\xff') == "b'\\x00\\xff'"
assert repr(b'back\\slash') == "b'back\\\\slash'"

# === Bytes repetition (*) ===
assert b'ab' * 3 == b'ababab'
assert 3 * b'ab' == b'ababab'
assert b'x' * 0 == b''
assert b'x' * -1 == b''
assert b'' * 5 == b''
assert b'ab' * 1 == b'ab'

# === Bytes indexing (getitem) ===
# Basic indexing - returns integer byte values
assert b'hello'[0] == 104
assert b'hello'[1] == 101
assert b'hello'[4] == 111

# Negative indexing
assert b'hello'[-1] == 111
assert b'hello'[-2] == 108
assert b'hello'[-5] == 104

# Single byte
assert b'x'[0] == 120
assert b'x'[-1] == 120

# ASCII printable range
assert b' '[0] == 32
assert b'~'[0] == 126

# Non-printable bytes
assert b'\x00'[0] == 0
assert b'\xff'[0] == 255
assert b'\n'[0] == 10
assert b'\t'[0] == 9

# Heap-allocated bytes
b = bytes(b'abc')
assert b[0] == 97
assert b[1] == 98
assert b[-1] == 99

# Variable index
b = b'xyz'
i = 1
assert b[i] == 121

# Verify return type is int
val = b'A'[0]
assert type(val) == int
assert val == 65

# Bool indices (True=1, False=0)
b = b'abc'
assert b[False] == 97
assert b[True] == 98

# === Bytes comparisons ===
assert b'abc' < b'abd'
assert b'abd' > b'abc'
assert b'abc' <= b'abc'
assert b'abc' <= b'abd'
assert b'abd' >= b'abd'
assert b'abd' >= b'abc'

# Different lengths
assert b'ab' < b'abc'
assert b'' < b'a'
assert b'abc' > b'ab'

# Non-ASCII byte values
assert b'\x00' < b'\xff'
assert b'\xfe' < b'\xff'

# Sorting
assert sorted([b'c', b'a', b'b']) == [b'a', b'b', b'c']
assert sorted([b'bb', b'a', b'ba']) == [b'a', b'ba', b'bb']

# Computed (heap-allocated) bytes order the same as literals, in every mix
built_c = b'ab' + b'c'
built_d = b'ab' + b'd'
assert built_c < built_d
assert built_d > built_c
assert built_c <= built_c
assert built_c < b'abd'
assert b'abc' < built_d
assert b'abd' >= built_c
assert min([built_d, built_c]) == b'abc'
assert sorted([built_d, b'abb', built_c]) == [b'abb', b'abc', b'abd']

# === bytes() constructor with keyword argument ===
assert bytes(source=b'hello') == b'hello'
assert bytes(source=3) == b'\x00\x00\x00'

# bytes() constructor error cases
try:
    bytes(wrong=3)
    assert False, 'bytes wrong kwarg should raise'
except TypeError as e:
    assert str(e) == "bytes() got an unexpected keyword argument 'wrong'", f'wrong: {e}'

try:
    bytes(3, source=3)
    assert False, 'bytes pos + kwarg should raise'
except TypeError as e:
    assert str(e) == "argument for bytes() given by name ('source') and position (1)", f'dup: {e}'

# === bytes() encoding a str source ===
assert bytes('x', 'utf-8') == b'x'
assert bytes('x', encoding='utf-8') == b'x'
assert bytes(source='x', encoding='utf-8') == b'x'
assert bytes('€', 'utf-8') == b'\xe2\x82\xac'
assert bytes('€', 'ascii', 'replace') == b'?'
assert bytes('abc', 'ascii', 'strict') == b'abc'

try:
    bytes('€', 'ascii')
    assert False, 'expected UnicodeEncodeError'
except UnicodeEncodeError as e:
    assert str(e) == "'ascii' codec can't encode character '\\u20ac' in position 0: ordinal not in range(128)"

# a str source requires an encoding — no silent UTF-8 default
try:
    bytes('x')
    assert False, 'expected TypeError'
except TypeError as e:
    assert str(e) == 'string argument without an encoding'

try:
    bytes('x', errors='strict')
    assert False, 'expected TypeError'
except TypeError as e:
    assert str(e) == 'string argument without an encoding'

# and an encoding requires a str source, checked before a lone errors
try:
    bytes(1, 'utf-8')
    assert False, 'expected TypeError'
except TypeError as e:
    assert str(e) == 'encoding without a string argument'

try:
    bytes(b'x', 'utf-8')
    assert False, 'expected TypeError'
except TypeError as e:
    assert str(e) == 'encoding without a string argument'

try:
    bytes(encoding='utf-8', errors='x')
    assert False, 'expected TypeError'
except TypeError as e:
    assert str(e) == 'encoding without a string argument'

try:
    bytes(b'x', errors='strict')
    assert False, 'expected TypeError'
except TypeError as e:
    assert str(e) == 'errors without a string argument'

try:
    bytes(errors='strict')
    assert False, 'expected TypeError'
except TypeError as e:
    assert str(e) == 'errors without a string argument'

# encoding/errors use the bad-arg wording ('None', not 'NoneType')
try:
    bytes('x', 1)
    assert False, 'expected TypeError'
except TypeError as e:
    assert str(e) == "bytes() argument 'encoding' must be str, not int"

try:
    bytes('x', None)
    assert False, 'expected TypeError'
except TypeError as e:
    assert str(e) == "bytes() argument 'encoding' must be str, not None"

try:
    bytes('x', 'utf-8', 1)
    assert False, 'expected TypeError'
except TypeError as e:
    assert str(e) == "bytes() argument 'errors' must be str, not int"

try:
    bytes('x', 'bogus')
    assert False, 'expected LookupError'
except LookupError as e:
    assert str(e) == 'unknown encoding: bogus'

# clinic's parenthesised total pre-count, with and without kwargs
try:
    bytes('x', 'utf-8', 'strict', 1)
    assert False, 'expected TypeError'
except TypeError as e:
    assert str(e) == 'bytes() takes at most 3 arguments (4 given)'

try:
    bytes('x', 'utf-8', 'strict', bogus=1)
    assert False, 'expected TypeError'
except TypeError as e:
    assert str(e) == 'bytes() takes at most 3 arguments (4 given)'

try:
    bytes('x', 'utf-8', encoding='q')
    assert False, 'expected TypeError'
except TypeError as e:
    assert str(e) == "argument for bytes() given by name ('encoding') and position (2)"

# === `in` / `not in` ===
# A bytes-like probe is a substring test; the empty probe is always present.
assert b'ab' in b'abc'
assert b'abc' in b'abc'
assert b'' in b'abc'
assert b'x' not in b'abc'
assert b'abcd' not in b'abc'
# An integer probe tests a single byte value; bools are ints.
assert 97 in b'abc'
assert 99 in b'abc'
assert 100 not in b'abc'
assert True in b'\x01'
# Concatenation yields heap bytes, exercising the non-interned container path.
heap_bytes = b'ab' + b'c'
assert b'ab' in heap_bytes
assert 99 in heap_bytes
assert b'x' not in heap_bytes
# Out-of-range integers are a ValueError, not simply absent.
try:
    256 in b'abc'
    assert False, 'expected ValueError for a byte above 255'
except ValueError as exc:
    assert str(exc) == 'byte must be in range(0, 256)'
try:
    -1 in b'abc'
    assert False, 'expected ValueError for a negative byte'
except ValueError as exc:
    assert str(exc) == 'byte must be in range(0, 256)'
# Big integers are integer probes too, so they are out of range rather than TypeErrors.
try:
    2**100 in b'abc'
    assert False, 'expected ValueError for a big int byte'
except ValueError as exc:
    assert str(exc) == 'byte must be in range(0, 256)'
try:
    -(2**100) in heap_bytes
    assert False, 'expected ValueError for a negative big int byte'
except ValueError as exc:
    assert str(exc) == 'byte must be in range(0, 256)'
big_base = 10
try:
    big_base**100 in heap_bytes
    assert False, 'expected ValueError for a computed big int byte'
except ValueError as exc:
    assert str(exc) == 'byte must be in range(0, 256)'
# Anything else is a TypeError -- being iterable does not make a valid probe.
try:
    'a' in b'abc'
    assert False, 'expected TypeError for a str probe'
except TypeError as exc:
    assert str(exc) == "a bytes-like object is required, not 'str'"
try:
    1.0 in b'abc'
    assert False, 'expected TypeError for a float probe'
except TypeError as exc:
    assert str(exc) == "a bytes-like object is required, not 'float'"

# === Concatenation TypeError wording ===
# CPython's bytes.__add__ returns NotImplemented for a non-buffer, then raises
# this after the right operand's __radd__ also declines.
assert b'ab' + b'c' == b'abc'
assert b'ab' + bytearray(b'c') == b'abc'


class _BytesRAdd:
    def __radd__(self, other):
        return ('radd', type(other).__name__)


assert b'a' + _BytesRAdd() == ('radd', 'bytes')

for left, right, message in (
    (b'a', 'b', "can't concat str to bytes"),
    (b'a', 1, "can't concat int to bytes"),
    (b'a', None, "can't concat NoneType to bytes"),
    (bytes(b'a'), 'b', "can't concat str to bytes"),
):
    try:
        left + right
        assert False, 'expected TypeError for bytes concat'
    except TypeError as exc:
        assert str(exc) == message

try:
    value = b'a'
    value += 'b'
    assert False, 'expected TypeError for bytes +='
except TypeError as exc:
    assert str(exc) == "can't concat str to bytes"
