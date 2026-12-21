import sys

# Tests for BigInt (arbitrary precision integer) support

import binascii
import json
import math
from collections import Counter, deque

# === Setup constants ===
MAX_I64 = 9223372036854775807  # i64::MAX
MIN_I64 = -MAX_I64 - 1  # i64::MIN (compute to avoid type checker overflow)


# CPython's specialized repetition slots may report a C ssize_t overflow.
def check_repetition_overflow(exc, sequence):
    expected = "cannot fit 'int' into an index-sized integer"
    if sys.platform == 'monty' or isinstance(sequence, (list, tuple)):
        assert str(exc) == expected
    else:
        # CPython's specialized str and bytes repetition can report C ssize_t overflow instead.
        assert str(exc) in (expected, 'Python int too large to convert to C ssize_t')


# === BigInt literals ===
# Monty supports parsing integer literals larger than i64
LITERAL_BIG = 10000000000000000000000000000000000000000
assert LITERAL_BIG == 10**40
assert str(LITERAL_BIG) == '10000000000000000000000000000000000000000'
assert type(LITERAL_BIG) == int

# Negative bigint literal (via unary negation)
NEG_BIG_LITERAL = -10000000000000000000000000000000000000000
assert NEG_BIG_LITERAL == -(10**40)
assert str(NEG_BIG_LITERAL) == '-10000000000000000000000000000000000000000'

# === BigInt literal arithmetic ===
# bigint_literal * int
assert 10000000000000000000000000000000000000000 * 2 == 2 * 10**40
assert 2 * 10000000000000000000000000000000000000000 == 2 * 10**40

# bigint_literal / int (true division)
assert 10000000000000000000000000000000000000000 / 2 == 10**40 / 2
assert 10000000000000000000000000000000000000000 / 10000000000000000000000000000000000000000 == 1.0

# bigint_literal // int (floor division)
assert 10000000000000000000000000000000000000000 // 3 == 10**40 // 3
assert 10000000000000000000000000000000000000000 // 10000000000000000000000000000000000000000 == 1

# bigint_literal % int (modulo)
assert 10000000000000000000000000000000000000000 % 7 == 10**40 % 7
assert 10000000000000000000000000000000000000001 % 10000000000000000000000000000000000000000 == 1

# bigint_literal + int
assert 10000000000000000000000000000000000000000 + 1 == 10**40 + 1
assert 1 + 10000000000000000000000000000000000000000 == 10**40 + 1

# bigint_literal - int
assert 10000000000000000000000000000000000000000 - 1 == 10**40 - 1
assert 10000000000000000000000000000000000000001 - 10000000000000000000000000000000000000000 == 1

# bigint_literal ** int
assert 10000000000000000000**2 == 10**38


# === Interned literals through integer consumers ===
def large_literal():
    return 18446744073709551616


literal = large_literal()
assert large_literal() is literal
assert int(literal) is literal
assert +literal is literal
computed = 1 << 64
for n in [literal, computed]:
    assert ~n == -18446744073709551617
    assert abs(n) == computed
    assert int(n) == computed
    assert float(n) == 18446744073709551616.0
    assert round(n) == computed
    assert round(n, 2) == computed
    assert round(n, -2) == 18446744073709551600
    assert math.floor(n) == computed
    assert math.ceil(n) == computed
    assert math.trunc(n) == computed
    assert complex(n) == complex(float(computed))
    assert n + 1j == complex(float(computed), 1)
    assert 1j + n == complex(float(computed), 1)
    assert bin(n) == '0b1' + '0' * 64
    assert oct(n) == '0o2000000000000000000000'
    assert hex(n) == '0x10000000000000000'
    assert pow(n, 3, 7) == 1
    assert f'{n:x}' == '10000000000000000'
    assert f'{n:.1f}' == '18446744073709551616.0'
    assert '%d' % n == '18446744073709551616'
    assert b'%x' % n == b'10000000000000000'
    assert '%.1f' % n == '18446744073709551616.0'
    assert b'%.1f' % n == b'18446744073709551616.0'
    assert json.dumps({n: n}) == '{"18446744073709551616": 18446744073709551616}'
    assert binascii.crc32(b'abc', n) == binascii.crc32(b'abc', 0)
    assert binascii.crc_hqx(b'abc', n) == binascii.crc_hqx(b'abc', 0)
    assert Counter('aba').most_common(n) == [('a', 2), ('b', 1)]
    assert {n: 'value'}[computed] == 'value'
    assert {computed: 'value'}[n] == 'value'
    for sequence in ['a', b'a', [1], (1,)]:
        try:
            sequence * n
            assert False, 'expected an oversized repetition count to raise'
        except OverflowError as exc:
            check_repetition_overflow(exc, sequence)
        try:
            n * sequence
            assert False, 'expected an oversized repetition count to raise'
        except OverflowError as exc:
            check_repetition_overflow(exc, sequence)
    for render, message in [
        (lambda: '%c' % n, 'format argument: %c argument not in range(0x110000)'),
        (lambda: b'%c' % n, 'format argument: %c argument not in range(256)'),
        (lambda: '%*s' % (n, 'a'), 'format argument 1: too big for width'),
        (lambda: deque([1]).rotate(n), 'Python int too large to convert to C ssize_t'),
    ]:
        try:
            render()
            assert False, 'expected an oversized integer argument to raise'
        except OverflowError as exc:
            assert str(exc) == message
    try:
        items = [1]
        items[n] = 2
        assert False, 'expected an oversized assignment index to raise'
    except IndexError as exc:
        assert str(exc) == "cannot fit 'int' into an index-sized integer"

# === int() parsing of big integers ===
assert int('10000000000000000000000000000000000000000') == 10**40
assert int('-10000000000000000000000000000000000000000') == -(10**40)
assert int('99999999999999999999999999999999999999999999999999') == 10**50 - 1

# === BigInt literal comparisons ===
assert 10000000000000000000000000000000000000000 > 9999999999999999999999999999999999999999
assert 10000000000000000000000000000000000000000 >= 10000000000000000000000000000000000000000
assert 9999999999999999999999999999999999999999 < 10000000000000000000000000000000000000000
assert 10000000000000000000000000000000000000000 <= 10000000000000000000000000000000000000000
assert 10000000000000000000000000000000000000000 == 10000000000000000000000000000000000000000
assert 10**40 == 10000000000000000000000000000000000000000
assert 10000000000000000000000000000000000000000 == 10**40
assert LITERAL_BIG - 1 < LITERAL_BIG < LITERAL_BIG + 1
assert 1267650600228229401496703205376 == 2.0**100
assert 2.0**100 == 1267650600228229401496703205376
assert 10000000000000000000000000000000000000000 != 10000000000000000000000000000000000000001

# bigint literal vs int comparisons
assert 10000000000000000000000000000000000000000 > 1
assert 1 < 10000000000000000000000000000000000000000

# === BigInt literal bool conversion ===
assert bool(10000000000000000000000000000000000000000)
assert bool(-10000000000000000000000000000000000000000)

# === BigInt literal hash consistency ===
# Same literal value should have same hash
h1 = hash(10000000000000000000000000000000000000000)
h2 = hash(10000000000000000000000000000000000000000)
assert h1 == h2

# Computed equal value should have same hash
h3 = hash(10**40)
assert h1 == h3

# === BigInt literal bitwise operations ===
assert 10000000000000000000000000000000000000000 & 0xFF == (10**40) & 0xFF
assert 10000000000000000000000000000000000000000 | 1 == (10**40) | 1
assert 10000000000000000000000000000000000000000 ^ 10000000000000000000000000000000000000000 == 0
assert 10000000000000000000000000000000000000000 >> 10 == (10**40) >> 10
assert 10000000000000000000000000000000000000000 << 10 == (10**40) << 10

# === Non-decimal BigInt literals ===
# Large hex literal (2^64)
big_hex = 0x10000000000000000
assert big_hex == 2**64

bigger_hex = 0x10000000000000000123
assert bigger_hex == 75557863725914323419427, f'large hex literal {bigger_hex}'

# Large binary literal (2^65)
big_bin = 0b100000000000000000000000000000000000000000000000000000000000000000
assert big_bin == 2**65

# Large octal literal
big_oct = 0o10000000000000000000000
assert big_oct == 8**22

# Underscores in large non-decimal
big_hex_underscore = 0x1_0000_0000_0000_0000
assert big_hex_underscore == 2**64

# === BigInt literal in collections ===
d = {10000000000000000000000000000000000000000: 'value'}
assert d[10000000000000000000000000000000000000000] == 'value'
assert d[10**40] == 'value'

lst = [10000000000000000000000000000000000000000, 20000000000000000000000000000000000000000]
assert lst[0] == 10**40
assert lst[1] == 2 * 10**40

# === BigInt literal repr/str ===
assert repr(10000000000000000000000000000000000000000) == '10000000000000000000000000000000000000000'
assert str(10000000000000000000000000000000000000000) == '10000000000000000000000000000000000000000'

# === Overflow promotion ===
bigger = MAX_I64 + 1
assert bigger == MAX_I64 + 1
assert bigger - 1 == MAX_I64

# === Subtraction overflow ===
smaller = MIN_I64 - 1
assert smaller == MIN_I64 - 1
assert smaller + 1 == MIN_I64

# === Multiplication overflow ===
mul_result = MAX_I64 * 2
expected_mul = MAX_I64 + MAX_I64
assert mul_result == expected_mul
trillion = 1000000000000
trillion_squared = trillion * trillion
assert trillion_squared == 1000000000000 * 1000000000000

# === Power overflow ===
pow_2_63 = 2**63
assert pow_2_63 == MAX_I64 + 1
pow_2_64 = 2**64
assert pow_2_64 == pow_2_63 * 2
pow_2_100 = 2**100
assert pow_2_100 > pow_2_64

# === Negative overflow ===
neg_bigger = -MAX_I64 - 2
assert neg_bigger == MIN_I64 - 1

# === Type is still int ===
assert type(bigger) == int
assert type(pow_2_100) == int

# === Mixed operations ===
add_result = bigger + 100
assert add_result == MAX_I64 + 101
add_result2 = 100 + bigger
assert add_result2 == MAX_I64 + 101
sub_result = bigger - 100
assert sub_result == MAX_I64 - 99
sub_result2 = 100 - bigger
expected_sub = -(MAX_I64 - 99)
assert sub_result2 == expected_sub
mul_result2 = bigger * 2
expected_mul2 = (MAX_I64 + 1) * 2
assert mul_result2 == expected_mul2
mul_result3 = 2 * bigger
assert mul_result3 == expected_mul2

# === BigInt with BigInt operations ===
big_a = 2**100
big_b = 2**100
big_sum = big_a + big_b
assert big_sum == 2**101
big_diff = big_a - big_b
assert big_diff == 0
big_prod = big_a * big_b
assert big_prod == 2**200

# === Comparisons ===
assert bigger > MAX_I64
assert MAX_I64 < bigger
assert bigger >= MAX_I64
assert MAX_I64 <= bigger
cmp_result = bigger == MAX_I64 + 1
assert cmp_result
cmp_result2 = bigger == MAX_I64
assert not cmp_result2, 'bigint != int'

# === BigInt comparisons ===
assert big_a == big_b
cmp_lt = big_a < big_b
assert not cmp_lt, 'bigint not < equal bigint'
big_double = big_a * 2
assert big_double > big_b

# === Hash consistency ===
# When a BigInt demotes to i64 range, its hash must match the equivalent int hash
# This is critical for dict key lookups to work correctly

# Test hash equality for values that fit in i64
computed_42 = (big_a - big_a) + 42  # Goes through BigInt arithmetic, demotes to 42
assert hash(computed_42) == hash(42)
assert hash(bigger - 1) == hash(MAX_I64)
assert hash(smaller + 1) == hash(MIN_I64)

# Test that hash(0) is consistent across computation paths
zero_via_bigint = big_a - big_a
assert hash(zero_via_bigint) == hash(0)

# Test dict key lookup works when inserting with int and looking up with computed bigint
d = {42: 'a'}
assert d[42] == 'a'
assert d[computed_42] == 'a'

# Test dict key lookup works when inserting with bigint and looking up with int
d2 = {computed_42: 'value'}
assert d2[42] == 'value'

# Large bigints (outside i64 range) as dict keys
d[bigger] = 'b'
assert d[bigger] == 'b'
d[big_a] = 'c'
assert d[big_a] == 'c'

# Verify large bigints with same value hash the same
big_copy = 2**100
assert hash(big_a) == hash(big_copy)

# Verify large bigints can be used interchangeably as dict keys
d3 = {big_a: 'original'}
assert d3[big_copy] == 'original'

# === Unary neg overflow ===
# Use 0 - MIN_I64 instead of -MIN_I64 to avoid type checker overflow
neg_min = 0 - MIN_I64
assert neg_min == MAX_I64 + 1

# === Floor division ===
fd_result = bigger // 2
fd_expected = (MAX_I64 + 1) // 2
assert fd_result == fd_expected
pow_2_50 = 2**50
fd_result2 = pow_2_100 // pow_2_50
assert fd_result2 == 2**50
fd_result3 = 100 // bigger
assert fd_result3 == 0
neg_bigger = -bigger
fd_neg_result = neg_bigger // 3
fd_neg_expected = (-(MAX_I64 + 1)) // 3
assert fd_neg_result == fd_neg_expected

# === Modulo ===
mod_result = bigger % 1000
mod_expected = (MAX_I64 + 1) % 1000
assert mod_result == mod_expected
mod_result2 = 100 % bigger
assert mod_result2 == 100
mod_result3 = pow_2_100 % (pow_2_50 + 1)
assert mod_result3 == 1

# === Builtin functions ===
abs_neg = abs(-bigger)
assert abs_neg == bigger
abs_pos = abs(bigger)
assert abs_pos == bigger
abs_min = abs(MIN_I64)
assert abs_min == MAX_I64 + 1

pow_result = pow(2, 100)
assert pow_result == pow_2_100
pow_bigger_2 = bigger * bigger
pow_result2 = pow(bigger, 2)
assert pow_result2 == pow_bigger_2

# === Modular powers ===
assert pow(3, -1, 11) == 4
assert pow(-3, -1, 11) == 7
assert pow(3, -2, -11) == -6
assert pow(0, -1, 1) == 0
assert pow(0, -1, -1) == 0
assert pow(0, 0, -11) == -10
assert pow(True, True, 11) == 1
assert type(pow(True, True, True)) is int

assert pow(MIN_I64, 2, MAX_I64) == 1
assert pow(MAX_I64 - 1, 2, MIN_I64) == MIN_I64 + 4
assert pow(3, -1, MIN_I64) == MIN_I64 + (MAX_I64 + 2) // 3
assert pow(3, MIN_I64, 11) == 9
assert pow(2, MAX_I64, 5) == 3

assert pow(pow_2_100, -1, pow_2_100 + 1) == pow_2_100
assert pow(3, -pow_2_100, 11) == 4
assert pow(MAX_I64, 2, bigger) == 1

assert bigger**-bigger == 0.0
assert bigger ** (-bigger - 1) == 0.0
assert (-1) ** bigger == 1
try:
    0**-bigger
    assert False, 'zero to a negative LongInt power should fail'
except ZeroDivisionError as e:
    assert str(e) == 'zero to a negative power'
try:
    pow(bigger, 3, 0)
    assert False, 'zero modulus with a LongInt base should fail'
except ValueError as e:
    assert str(e) == 'pow() 3rd argument cannot be 0'

huge_negative_exponent = -(10**400)
for base in (2, -2, 1, -1):
    try:
        base**huge_negative_exponent
        assert False, 'an exponent too large for float conversion should fail'
    except OverflowError as e:
        assert str(e) == 'int too large to convert to float'

# Mixed immediate and heap-backed numeric operands
assert bigger + 0.5 == 9.223372036854776e18
assert 0.5 + bigger == 9.223372036854776e18
assert bigger - 0.5 == 9.223372036854776e18
assert 0.5 - bigger == -9.223372036854776e18
assert bigger * 0.5 == 4.611686018427388e18
assert 0.5 * bigger == 4.611686018427388e18
assert bigger + True == bigger + 1
assert True + bigger == bigger + 1
assert bigger - True == MAX_I64
assert True - bigger == -MAX_I64
assert bigger * True == bigger
assert True * bigger == bigger
assert bigger * False == 0
assert False * bigger == 0

# Reflected shifts by heap-backed integer counts
assert False << bigger == 0
assert True >> bigger == 0

dm = divmod(bigger, 1000)
dm_quot = dm[0]
dm_rem = dm[1]
expected_quot = bigger // 1000
expected_rem = bigger % 1000
assert dm_quot == expected_quot
assert dm_rem == expected_rem
dm2 = divmod(pow_2_100, pow_2_50)
assert dm2[0] == pow_2_50
assert dm2[1] == 0

hex_result = hex(bigger)
assert hex_result == '0x8000000000000000'
hex_neg = hex(-bigger)
assert hex_neg == '-0x8000000000000000'

bin_result = bin(bigger)
assert bin_result == '0b1000000000000000000000000000000000000000000000000000000000000000'
bin_neg = bin(-bigger)
assert bin_neg == '-0b1000000000000000000000000000000000000000000000000000000000000000'

oct_result = oct(bigger)
assert oct_result == '0o1000000000000000000000'
oct_neg = oct(-bigger)
assert oct_neg == '-0o1000000000000000000000'

# === Repr and str ===
repr_result = repr(bigger)
str_result = str(bigger)
expected_repr = str(MAX_I64 + 1)
assert repr_result == expected_repr
assert str_result == expected_repr

# === Bool conversion ===
assert bool(bigger)
assert bool(-bigger)

# === Demote back to i64 ===
demote_result = bigger - bigger
assert demote_result == 0
demote_result2 = bigger - 1
assert demote_result2 == MAX_I64

# === Bug 1: 0 ** 0 with LongInt exponent ===
big = 2**100
assert 0**big == 0
assert 1**big == 1
# Edge case: 0 ** 0 where 0 is a LongInt
zero_big = big - big  # LongInt zero (actually demotes to int, so test with computed zero)
assert 0**zero_big == 1
assert 5**zero_big == 1

# === Bug 2: Modulo with negative divisor ===
assert 5 % -3 == -1
assert -5 % 3 == 1
assert -5 % -3 == -2
assert 7 % -4 == -1

# === Bug 3: += overflow ===
x = MAX_I64
x += 1
assert x == MAX_I64 + 1
y = MIN_I64
y += -1
assert y == MIN_I64 - 1

# === Bug 4: LongInt * sequence ===
big = 2**100
assert 'a' * 0 == ''
assert [1] * 0 == []
# Sequence * LongInt (where LongInt is heap-allocated)
# Note: CPython doesn't support seq * huge_negative_longint (OverflowError)
# Test with positive LongInt - should raise OverflowError for repeat count too large
# But we can test heap-allocated LongInt by using a value that demotes
big_then_small = big - big + 3  # Results in 3 (goes through LongInt arithmetic)
assert 'ab' * big_then_small == 'ababab'

# === Bug 5: True division with LongInt ===
big = 2**100
assert big / 2 == 2.0**99
# 1 / 2**100 is a very small positive number, not exactly 0.0
tiny = 1 / big
assert tiny > 0.0 and tiny < 1e-29, 'int / huge_bigint approaches 0'
assert big / big == 1.0
assert big / 2.0 == 2.0**99
tiny_f = 1.0 / big
assert tiny_f > 0.0 and tiny_f < 1e-29, 'float / huge_bigint approaches 0'

# === Bug 6: Bitwise with LongInt ===
big = 2**100
assert big & 0xFF == 0
assert big | 1 == big + 1
assert big ^ big == 0
assert big >> 50 == 2**50
assert 1 << 100 == big
assert (big + 0xFF) & 0xFF == 0xFF

# === Large result operations (should succeed without a memory limit) ===
# These are large but allowed since the test runner sets no memory limit
x = 2**100000  # ~12.5KB - well under any reasonable limit
assert x > 0

y = 1 << 100000
assert y > 0

# Edge cases (constant-size results) - always succeed
assert 0**10000000 == 0
assert 1**10000000 == 1
assert (-1) ** 10000000 == 1
assert (-1) ** 10000001 == -1
assert 0 << 10000000 == 0

# === Shift counts beyond 64 bits ===
# zero stays zero, and a right shift past every bit leaves only the sign
assert 0 << 2**64 == 0
assert False << 2**100 == 0
assert 2**100 >> 2**64 == 0
assert -(2**100) >> 2**64 == -1
huge = 2**100
huge >>= 2**70
assert huge == 0
huge = -(2**100)
huge >>= 2**70
assert huge == -1

# === LongInt in range() ===
# Note: Monty raises OverflowError immediately for range(10**100), while CPython
# only raises when iterating or calling len(). We accept this difference for safety.
big = 2**100
small_via_big = big - big + 5  # LongInt that demotes to 5
r = range(small_via_big)
assert list(r) == [0, 1, 2, 3, 4]

r2 = range(small_via_big, small_via_big + 3)
assert list(r2) == [5, 6, 7]

r3 = range(0, 10, big - big + 2)
assert list(r3) == [0, 2, 4, 6, 8]

# === Integer computed via LongInt arithmetic ===
# These values go through BigInt arithmetic but demote to regular Int via into_value()
idx = big - big + 1  # Results in Value::Int(1) after demotion
assert [10, 20, 30][idx] == 20
assert (10, 20, 30)[idx] == 20
assert 'abc'[idx] == 'b'
assert b'abc'[idx] == ord('b')
assert range(10)[idx] == 1

# Negative index computed via LongInt arithmetic
neg_idx = big - big - 1  # Results in Value::Int(-1) after demotion
assert [10, 20, 30][neg_idx] == 30
assert (10, 20, 30)[neg_idx] == 30
assert 'abc'[neg_idx] == 'c'
assert b'abc'[neg_idx] == ord('c')
assert range(10)[neg_idx] == 9

# List assignment with LongInt index
lst = [1, 2, 3]
lst[idx] = 42
assert lst == [1, 42, 3]
lst[neg_idx] = 99
assert lst == [1, 42, 99]

# === String/bytes * LongInt ===
count = big - big + 3
assert 'ab' * count == 'ababab'
assert count * 'ab' == 'ababab'
assert b'ab' * count == b'ababab'
assert count * b'ab' == b'ababab'

# Negative LongInt repeat
neg = big - big - 2
assert 'ab' * neg == ''
assert b'ab' * neg == b''

# Zero LongInt repeat
zero = big - big
assert 'ab' * zero == ''
assert b'ab' * zero == b''

# === Mixed int/float arithmetic with long ints ===
big = 2**70
assert big // 3.0 == 3.935305402391371e20
assert -big // 3.0 == -3.935305402391371e20
assert 3.0 // big == 0.0
assert big % 3.0 == 1.0
assert -big % 3.0 == 2.0
assert big % -3.0 == -2.0
assert 3.0 % -big == -1.1805916207174113e21
assert divmod(-big, 3.0) == (-3.935305402391371e20, 2.0)
assert divmod(3.0, -big) == (-1.0, -1.1805916207174113e21)
assert 1.0**big == 1.0
assert 0.5**big == 0.0
assert big**1.5 == 4.056481920730334e31
assert big**-1 == 8.470329472543003e-22
assert pow(0.5, big) == 0.0
assert pow(big, 1.5) == 4.056481920730334e31
assert pow(big, -1) == 8.470329472543003e-22
assert 2**-big == 0.0
assert float(big) == 1.1805916207174113e21
assert float(-big) == -1.1805916207174113e21
assert float(100000000000000000000000000000) == 1e29
assert 100000000000000000000000000000 * 1.0 == 1e29

for compute in [lambda: big / 0.0, lambda: big // 0.0, lambda: big % 0.0, lambda: divmod(big, 0.0)]:
    try:
        compute()
        assert False, 'expected ZeroDivisionError'
    except ZeroDivisionError as e:
        assert str(e) == 'division by zero'

for compute in [lambda: 0.0**-big, lambda: pow(0.0, -big)]:
    try:
        compute()
        assert False, 'expected ZeroDivisionError'
    except ZeroDivisionError as e:
        assert str(e) == 'zero to a negative power'

# === Float conversion overflow ===
# Every mixed int/float operation converts the int the way float() does, so an int
# beyond the float range raises instead of turning into inf.
huge = 10**400
for compute in [
    lambda: float(huge),
    lambda: huge + 1.0,
    lambda: 1.0 + huge,
    lambda: huge - 1.0,
    lambda: 1.0 - huge,
    lambda: huge * 1.0,
    lambda: 1.0 * huge,
    lambda: -huge * 1.0,
    lambda: huge / 1.0,
    lambda: 1.0 / huge,
    lambda: huge // 1.0,
    lambda: 1.0 // huge,
    lambda: huge % 1.0,
    lambda: 1.0 % huge,
    lambda: divmod(huge, 1.0),
    lambda: divmod(1.0, huge),
    lambda: huge**1.5,
    lambda: 1.5**huge,
    lambda: huge**-1,
    lambda: 2**-huge,
    lambda: pow(huge, 1.5),
    lambda: pow(1.5, huge),
    lambda: pow(huge, -1),
    lambda: pow(2, -huge),
    lambda: huge * float('inf'),
    lambda: huge * float('nan'),
]:
    try:
        compute()
        assert False, 'expected OverflowError'
    except OverflowError as e:
        assert str(e) == 'int too large to convert to float'

x = 1.0
try:
    x *= huge
    assert False, 'expected OverflowError'
except OverflowError as e:
    assert str(e) == 'int too large to convert to float'

# Comparisons are exact and never convert.
assert 1.0 < huge
assert huge != 1.0

# float() rounds half to even at the float boundary and its range edge.
assert float(2**64 + 2**11) == 1.8446744073709552e19
assert float(2**64 + 2**11 + 1) == 1.8446744073709556e19
assert float(2**64 + 3 * 2**11) == 1.844674407370956e19
assert float(2**1024 - 2**971) == 1.7976931348623157e308
assert float(2**1024 - 2**970 - 1) == 1.7976931348623157e308
try:
    float(2**1024 - 2**970)
    assert False, 'expected OverflowError'
except OverflowError as e:
    assert str(e) == 'int too large to convert to float'

# === True division rounds once ===
# int / int divides the integers and rounds to the nearest float, so operands beyond
# the float range still divide, and i64 operands above 2**53 do not round twice.
assert huge / huge == 1.0
assert (huge + 1) / huge == 1.0
assert huge / (huge // 2) == 2.0
assert 1 / huge == 0.0
assert str(-1 / huge) == '-0.0'
assert (2**1024 - 2**971) / 1 == 1.7976931348623157e308
assert (2**1024 - 2**970 - 1) / 1 == 1.7976931348623157e308
assert (2**63 - 1) / (2**62 + 1) == 2.0
assert -(2**63) / 3 == -3.0744573456182584e18
assert 1 / 2**1074 == 5e-324
assert 1 / 2**1075 == 0.0
assert 3 / 2**1076 == 5e-324
assert 3 / 2**1075 == 1e-323
assert 5 / 2**1075 == 1e-323

for compute in [lambda: huge / 1, lambda: -huge / 3, lambda: (2**1024 - 2**970) / 1, lambda: huge / -(2**70)]:
    try:
        compute()
        assert False, 'expected OverflowError'
    except OverflowError as e:
        assert str(e) == 'integer division result too large for a float'

# A zero base still converts the exponent first, so an out-of-range exponent overflows
# before the zero-to-a-negative-power check.
for compute in [lambda: 0**-huge, lambda: pow(0, -huge), lambda: False**-huge, lambda: pow(False, -huge)]:
    try:
        compute()
        assert False, 'expected OverflowError'
    except OverflowError as e:
        assert str(e) == 'int too large to convert to float'
for compute in [lambda: 0**-big, lambda: pow(0, -big), lambda: False**-big, lambda: (big - big) ** -big]:
    try:
        compute()
        assert False, 'expected ZeroDivisionError'
    except ZeroDivisionError as e:
        assert str(e) == 'zero to a negative power'
assert 0 / big == 0.0
assert str(0 / -big) == '-0.0'
assert str(-0.0 // big) == '-0.0'
