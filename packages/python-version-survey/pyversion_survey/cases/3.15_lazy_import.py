import sys

lazy import fractions

print('fractions' in sys.modules)
print(fractions.Fraction(1, 3) * 3)
print('fractions' in sys.modules)
lazy = 'still a name'
print(lazy)
