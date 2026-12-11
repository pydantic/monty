# === Construction boundaries ===
assert list(range(-3, 2)) == [-3, -2, -1, 0, 1]
assert list(range(3, 3)) == []
assert list(range(5, 3)) == []
assert list(range(0, 5, -1)) == []
assert list(range(0, 10, 10)) == [0]
assert list(range(0, 10, 20)) == [0]

# === tuple(range()) conversions ===
assert tuple(range(3)) == (0, 1, 2)
assert tuple(range(1, 4)) == (1, 2, 3)
assert tuple(range(0, 6, 2)) == (0, 2, 4)

# === range in for loops ===
total = 0
for i in range(5):
    total = total + i
assert total == 10

total2 = 0
for i in range(1, 4):
    total2 = total2 + i
assert total2 == 6

total3 = 0
for i in range(0, 10, 2):
    total3 = total3 + i
assert total3 == 20

# count down
countdown = []
for i in range(3, 0, -1):
    countdown.append(i)
assert countdown == [3, 2, 1]

# === range repr ===
assert repr(range(0, 10, 1)) == 'range(0, 10)'
assert repr(range(5, 0, -1)) == 'range(5, 0, -1)'

assert type(range(5)) is range

# === range bool (truthiness) ===
assert bool(range(5)) == True
assert bool(range(1, 5)) == True
assert bool(range(0)) == False
assert bool(range(5, 5)) == False
assert bool(range(5, 0)) == False
assert bool(range(5, 0, -1)) == True
assert bool(range(0, 5, -1)) == False

# === range isinstance ===
assert isinstance(range(5), range)

# === len(range()) ===
assert len(range(5)) == 5
assert len(range(0)) == 0
assert len(range(1, 5)) == 4
assert len(range(0, 10, 2)) == 5
assert len(range(10, 0, -1)) == 10
assert len(range(0, 10, 3)) == 4
assert len(range(-(2**62), 2**62 - 1)) == 2**63 - 1
try:
    assert len(range(-(2**62), (2**62))) == 2**63
    assert False, 'len(range with bounds at int64 limits should raise OverflowError'
except OverflowError as e:
    assert str(e) == 'Python int too large to convert to C ssize_t', str(e)

# === Range indexing (getitem) ===
# Basic indexing for range(stop)
r = range(5)
assert r[0] == 0
assert r[1] == 1
assert r[4] == 4

# Negative indexing
assert r[-1] == 4
assert r[-2] == 3
assert r[-5] == 0

# Range with start
r = range(10, 15)
assert r[0] == 10
assert r[1] == 11
assert r[4] == 14
assert r[-1] == 14
assert r[-5] == 10

# Range with step
r = range(0, 10, 2)
assert r[0] == 0
assert r[1] == 2
assert r[2] == 4
assert r[3] == 6
assert r[4] == 8
assert r[-1] == 8
assert r[-2] == 6

# Range with step 3
r = range(1, 10, 3)
assert r[0] == 1
assert r[1] == 4
assert r[2] == 7
assert r[-1] == 7

# Range with negative step
r = range(10, 0, -1)
assert r[0] == 10
assert r[1] == 9
assert r[9] == 1
assert r[-1] == 1
assert r[-10] == 10

# Range with negative step and larger step
r = range(10, 0, -2)
assert r[0] == 10
assert r[1] == 8
assert r[2] == 6
assert r[3] == 4
assert r[4] == 2
assert r[-1] == 2

# Range starting from negative
r = range(-5, 0)
assert r[0] == -5
assert r[2] == -3
assert r[-1] == -1

# Single element range
r = range(42, 43)
assert r[0] == 42
assert r[-1] == 42

# Variable index
r = range(100)
i = 50
assert r[i] == 50

# Bool indices (True=1, False=0)
r = range(10, 15)
assert r[False] == 10
assert r[True] == 11

# === Range containment ('in' operator) ===
# Range with start
assert 10 in range(10, 15)
assert 14 in range(10, 15)
assert 15 not in range(10, 15)
assert 9 not in range(10, 15)

# Range with negative step
assert 10 in range(10, 0, -1)
assert 1 in range(10, 0, -1)
assert 0 not in range(10, 0, -1)
assert 11 not in range(10, 0, -1)

# Negative step with step > 1
assert 10 in range(10, 0, -2)
assert 8 in range(10, 0, -2)
assert 9 not in range(10, 0, -2)

# Negative ranges
assert -3 in range(-5, 0)
assert 0 not in range(-5, 0)

# Float containment (floats equal to integers are contained)
assert 3.0 in range(5)
assert 0.0 in range(5)
assert 4.0 in range(5)
assert 3.5 not in range(5)
assert 5.0 not in range(5)
assert 2.0 in range(0, 10, 2)
assert 3.0 not in range(0, 10, 2)
assert 0j in range(0, 10, 2)
assert 2 + 0j in range(0, 10, 2)
assert 3 + 0j not in range(0, 10, 2)
assert 2 + 1j not in range(0, 10, 2)
assert 2.5 + 0j not in range(0, 10, 2)
assert complex(float('inf'), 0) not in range(0, 10, 2)
assert -1.0 not in range(5)

# Bool as container element (True=1, False=0 for comparison)
assert True in range(5)
assert False in range(5)
assert True not in range(0)

# Large ranges which can hit monty's range i64 limits should not panic
assert range(-(2**63), 2**63 - 1)[0] == -(2**63)
assert range(-(2**63), 2**63 - 1, 2**63 - 1)[2] == 2**63 - 2

# === Check that containment doesn't overflow i64 calculation ===
assert 100 in range(-(2**63), 2**63 - 1, 3)
assert 101 not in range(-(2**63), 2**63 - 1, 3)
assert -(2**63) in range(-(2**63), 2**63 - 1, 1)
assert (2**63 - 2) in range(-(2**63), 2**63 - 1, 1)
assert (2**63 - 1) not in range(-(2**63), 2**63 - 1, 1)
assert -1 in range(2**63 - 1, -(2**63), -1)
assert (2**63 - 1) in range(2**63 - 1, -(2**63), -1)
assert -(2**63) not in range(2**63 - 1, -(2**63), -1)

# === Ranges with different bounds can compare equal and serve as the same dict key ===
assert range(5, 0, -2) == range(5, -1, -2)
assert {range(0, 1, 1): 'a'}[range(0, 2, 2)] == 'a'

# A float probe at the i64 boundary must not saturate into the range: 2**63 has
# no i64 representation, so a naive bounds check truncates it onto the first member.
big_desc = range(2**63 - 1, 2**63 - 4, -1)
assert len(big_desc) == 3
assert (2**63 - 1) in big_desc
assert 2.0**63 not in big_desc
assert 9223372036854775808.0 not in big_desc
# Bools are ints, so they follow the integer fast path.
assert True in range(3)
assert False in range(3)
assert True not in range(2, 5)
# Other non-numeric probes are absent rather than a TypeError.
assert None not in range(5)
assert (1,) not in range(5)
assert [1] not in range(5)

# === Slicing maps the slice stop through the range, as CPython does ===
# Equality compares elements, so check the stop itself and the repr.
assert repr(range(10)[1:8:3]) == 'range(1, 8, 3)'
assert repr(range(10)[::3]) == 'range(0, 10, 3)'
assert repr(range(10)[::-3]) == 'range(9, -1, -3)'
assert repr(range(10)[8:1:-3]) == 'range(8, 1, -3)'
assert repr(range(10, 0, -2)[::2]) == 'range(10, 0, -4)'
assert repr(range(10)[5:2:2]) == 'range(5, 2, 2)'
assert repr(range(10)[2:7:-2]) == 'range(2, 7, -2)'
assert range(1, 10, 2)[::2].stop == 11
assert range(10)[2:9:2].stop == 9
assert range(10)[9:2:-2].stop == 2
assert range(10)[:: 2**63 - 1].stop == 10
assert list(range(10)[1:8:3]) == [1, 4, 7]

# === range attributes and count/index ===
r = range(1, 10, 3)
assert range(5)[1:3].start == 1

for name in ('start', 'stop', 'step'):
    try:
        setattr(r, name, 3)
        assert False, 'expected AttributeError'
    except AttributeError as exc:
        assert str(exc) == 'readonly attribute'

assert r.count(1) == 1
assert r.count(2) == 0
assert range(2).count(True) == 1
assert r.count(4.0) == 1
assert r.count('a') == 0
assert r.count(10**100) == 0
assert range.count(r, 4) == 1

assert r.index(7) == 2
assert range.index(r, 7) == 2
assert range(10, 0, -2).index(4) == 3
assert range(-5, 5).index(-3) == 2
assert r.index(7.0) == 2
assert range(2**62, 2**63 - 1, 2**61).index(2**62 + 2**61) == 1


def check_error(call, error_type, message):
    try:
        call()
        assert False, f'expected {error_type.__name__}'
    except error_type as exc:
        assert str(exc) == message


check_error(lambda: range(0).index(0), ValueError, 'range.index(x): x not in range')
check_error(lambda: r.index(10**100), ValueError, 'range.index(x): x not in range')
check_error(lambda: r.index('a'), ValueError, 'sequence.index(x): x not in sequence')
check_error(lambda: r.index(None), ValueError, 'sequence.index(x): x not in sequence')
check_error(lambda: r.index(2.0), ValueError, 'sequence.index(x): x not in sequence')

check_error(lambda: r.count(), TypeError, 'range.count() takes exactly one argument (0 given)')
check_error(lambda: r.count(1, 2), TypeError, 'range.count() takes exactly one argument (2 given)')
check_error(lambda: r.count(x=1), TypeError, 'range.count() takes no keyword arguments')
check_error(lambda: r.index(), TypeError, 'range.index() takes exactly one argument (0 given)')
check_error(lambda: r.index(1, 2), TypeError, 'range.index() takes exactly one argument (2 given)')
check_error(lambda: r.index(x=1), TypeError, 'range.index() takes no keyword arguments')

# === Arbitrary-precision range bounds (#1608) ===
big = range(2**63)
assert big.start == 0
assert big.stop == 2**63
assert big.step == 1
assert repr(big) == f'range(0, {2**63})'
assert bool(big) is True
assert bool(range(-(2**100))) is False
assert bool(range(2**100, 0)) is False
check_error(lambda: len(big), OverflowError, 'Python int too large to convert to C ssize_t')
assert len(range(2**100, 2**100 + 5)) == 5

# Containment across i64 / BigInt / float / complex
# Use short-length bigint ranges for float/complex probes because CPython's
# range.__contains__ only has an O(1) fast path for exact ints.
assert (2**63 - 1) in big
assert 2**63 not in big
assert 2**100 in range(0, 2**100 + 1, 2)
assert (2**100 + 1) not in range(0, 2**100 + 1, 2)
big_near_63 = range(2**63 - 1, 2**63 + 2)
assert 2.0**63 in big_near_63
assert 2.0**100 in range(2**100 - 4, 2**100 + 2, 2)
assert complex(2.0**63, 0.0) in big_near_63
assert complex(2.0**63, 1.0) not in big_near_63

# Indexing and slicing beyond i64
wide = range(-(2**63), 2**63)
assert wide[0] == -(2**63)
assert wide[2**63] == 0
assert wide[-1] == 2**63 - 1
assert wide[-(2**64)] == -(2**63)
check_error(lambda: wide[2**64], IndexError, 'range object index out of range')
check_error(lambda: wide[-(2**64) - 1], IndexError, 'range object index out of range')
check_error(lambda: range(5)['a'], TypeError, 'range indices must be integers or slices, not str')
assert range(2**100, 2**100 + 10, 3)[2] == 2**100 + 6
assert wide[2**63 : 2**63 + 2] == range(0, 2)
assert range(-(2**63), 2**63 - 1)[::1] == range(-(2**63), 2**63 - 1)
huge_slice = range(10)[10**30 : 10**31 : 10**30]
assert (huge_slice.start, huge_slice.stop, huge_slice.step) == (10, 10, 10**30)

# Equality and hashing agree across Small and Big storage boundaries
assert range(0, 2**63 - 1, 2) == range(0, 2**63, 2)
assert hash(range(0, 2**63 - 1, 2)) == hash(range(0, 2**63, 2))
assert {range(0, 2**63 - 1, 2): 'ok'}[range(0, 2**63, 2)] == 'ok'
assert range(0, 1, 1) == range(0, 2**100, 2**100)
assert hash(range(0, 1, 1)) == hash(range(0, 2**100, 2**100))
assert range(0, 0, 1) == range(2**100, 0, 1)
assert hash(range(0, 0, 1)) == hash(range(2**100, 0, 1))

# count() and index() on large ranges
assert range(2**100).count(2**99) == 1
assert range(2**100).count(2**100) == 0
assert range(2**100).index(2**99) == 2**99
assert range(2**63 - 1, 2**63 + 2).count(2.0**63) == 1
assert range(2**63 - 1, 2**63 + 2).index(2.0**63) == 1

# Forward and lazy reverse iteration on large ranges
assert list(range(2**63 - 1, 2**63 + 2)) == [2**63 - 1, 2**63, 2**63 + 1]
assert list(reversed(range(2**63 - 1, 2**63 + 2))) == [2**63 + 1, 2**63, 2**63 - 1]
assert next(reversed(range(2**100))) == 2**100 - 1
assert next(reversed(range(0, -(2**63), -(2**63)))) == 0
assert type(reversed(range(3))) is type(iter(range(3)))

# repr enforces int_max_str_digits on oversized bounds
try:
    repr(range(10**4301))
    assert False, 'expected ValueError for repr exceeding int_max_str_digits'
except ValueError:
    pass
