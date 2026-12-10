import math
from decimal import Decimal
from fractions import Fraction

# === Construction and normalization ===
assert Fraction() == 0
assert Fraction(-12, -18).as_integer_ratio() == (2, 3)
assert Fraction(' -1_2 / 1_8 ') == Fraction(-2, 3)
assert Fraction('1.25e-2') == Fraction(1, 80)
assert Fraction(0.1).as_integer_ratio() == (0.1).as_integer_ratio()
assert Fraction.from_number(Decimal('1.25')) == Fraction(5, 4)
assert Fraction(Fraction(2, 3), Fraction(5, 7)) == Fraction(14, 15)
assert Fraction(math.pi).limit_denominator(100) == Fraction(311, 99)

# === Arithmetic and comparison ===
a = Fraction(2, 3)
b = Fraction(3, 4)
assert a + b == Fraction(17, 12)
assert 1 - a == Fraction(1, 3)
assert a * b == Fraction(1, 2)
assert a / b == Fraction(8, 9)
assert divmod(b, a) == (1, Fraction(1, 12))
assert a**-2 == Fraction(9, 4)
assert 0 < a < b <= 0.75, 'fractions compare with ints, floats and other fractions'
assert sorted([b, a, Fraction(1, 4)]) == [Fraction(1, 4), a, b]
assert float(a) == 2 / 3
assert (int(-a), math.floor(-a), math.ceil(-a)) == (0, -1, 0)
assert round(a, 2) == Fraction(67, 100)
assert bool(Fraction()) is False
assert bool(a) is True
assert repr(a) == 'Fraction(2, 3)'
assert str(a) == '2/3'

# === Equal numeric keys ===
keyed = {Fraction(1, 2): 'half', Fraction(2**70): 'large'}
assert keyed[0.5] == 'half'
assert keyed[2**70] == 'large'
assert len({a, Fraction(4, 6)}) == 1

try:
    Fraction(7, 0)
    assert False, 'expected ZeroDivisionError'
except ZeroDivisionError as exc:
    assert str(exc) == 'Fraction(7, 0)'
