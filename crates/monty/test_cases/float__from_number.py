# === float.from_number(number, /) ===
import math
from decimal import Decimal

# Standard numeric types
assert float.from_number(0) == 0.0
assert type(float.from_number(0)) is float
assert float.from_number(42) == 42.0
assert float.from_number(-17) == -17.0
assert float.from_number(10**30) == 1e30
assert float.from_number(True) == 1.0
assert type(float.from_number(True)) is float
assert float.from_number(False) == 0.0
assert float.from_number(3.14) == 3.14
assert math.copysign(1.0, float.from_number(-0.0)) == -1.0
assert math.isinf(float.from_number(float('inf')))
assert math.isinf(float.from_number(float('-inf')))
assert math.isnan(float.from_number(float('nan')))
assert float.from_number(Decimal('12.5')) == 12.5

# Instance method invocation
assert (1.0).from_number(7) == 7.0
assert (0.0).from_number(2.5) == 2.5


# Custom __float__ and __index__ protocols
class HasFloat:
    def __float__(self):
        return 4.25


class HasIndex:
    def __index__(self):
        return 99


assert float.from_number(HasFloat()) == 4.25
assert float.from_number(HasIndex()) == 99.0

# === Error cases ===
for bad, type_name in [
    ('1.5', 'str'),
    (b'1.5', 'bytes'),
    (None, 'NoneType'),
    (1 + 2j, 'complex'),
    ([1], 'list'),
]:
    try:
        float.from_number(bad)
        assert False, f'expected TypeError for {type_name}'
    except TypeError as e:
        assert str(e) == f'must be real number, not {type_name}'

try:
    float.from_number(10**400)
    assert False, 'expected OverflowError'
except OverflowError as e:
    assert str(e) == 'int too large to convert to float'

try:
    float.from_number()
    assert False, 'expected TypeError'
except TypeError as e:
    assert str(e) == 'float.from_number() takes exactly one argument (0 given)'

try:
    float.from_number(1, 2)
    assert False, 'expected TypeError'
except TypeError as e:
    assert str(e) == 'float.from_number() takes exactly one argument (2 given)'

try:
    float.from_number(number=1)
    assert False, 'expected TypeError'
except TypeError as e:
    assert str(e) == 'float.from_number() takes no keyword arguments'
