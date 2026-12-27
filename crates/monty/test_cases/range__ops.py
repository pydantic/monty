import sys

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

# A loop owns its position, even when several loops share one range.
r = range(3)
alias = r
other = range(3)
assert alias is r and id(alias) == id(r)
if sys.platform == 'monty':
    assert r is other and id(r) == id(other)
    assert r is range(0, 3, 1) and r[:] is r
else:
    assert r is not other and id(r) != id(other) and r[:] is not r
assert [(i, j) for i in r for j in alias if i < j] == [(0, 1), (0, 2), (1, 2)]
assert list(r) == [0, 1, 2]
assert list(reversed(r)) == [2, 1, 0]

it = iter(r)
assert iter(it) is it
for i in it:
    assert i == 0
    break
assert next(it) == 1
assert list(it) == [2]


def delegate_range():
    yield from r


assert list(delegate_range()) == [0, 1, 2]
assert list(i for i in r) == [0, 1, 2]

# The final step can overshoot the signed 32-bit boundary in either direction.
lo, hi = -(2**31), 2**31 - 1
assert [i for i in range(hi - 1, hi, 5)] == [hi - 1]
assert [i for i in range(lo + 1, lo, -5)] == [lo + 1]
assert [i for i in range(hi, lo, lo)] == [hi, -1]
assert [i for i in range(hi, hi + 3)] == [hi, hi + 1, hi + 2]
assert [i for i in range(lo - 1, lo + 1)] == [lo - 1, lo]
assert [i for i in range(0, 10, hi + 1)] == [0]
assert [i for i in range(1, 1)] == []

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

# Each parameter contributes to identity, even when the sequences are equal.
empty = range(0)
for different in (range(1, 0), range(-1), range(0, 0, -1)):
    assert different == empty and hash(different) == hash(empty)
    assert different is not empty and id(different) != id(empty)
wide_a = range(2**31)
wide_b = range(2**31)
assert wide_a is not wide_b and id(wide_a) != id(wide_b)

# Comparison, hashing and slicing cross the inline/heap boundary.
small = range(1)
wide = small[:: 2**32]
assert wide.step == 2**32
assert small == wide and wide == small and hash(small) == hash(wide)
assert {small: 1}[wide] == {wide: 1}[small] == 1
assert range(2**32)[:3] == range(3)


# A range defers equality to the other operand when it is not a range.
class MatchesRange:
    def __eq__(self, other):
        return isinstance(other, range)


assert small == MatchesRange()
assert wide == MatchesRange()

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
