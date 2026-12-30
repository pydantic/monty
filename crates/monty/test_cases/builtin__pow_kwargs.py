assert pow(base=2, exp=5) == 32, 'all by keyword'
assert pow(2, exp=5) == 32, 'keyword exponent'
assert pow(2, 5, mod=3) == 2, 'keyword modulus'
assert pow(mod=3, exp=5, base=2) == 2, 'keyword order does not matter'
assert pow(2, 5, mod=None) == 32, 'explicit None modulus'

try:
    pow(2, 5, modulus=3)
    assert False, 'expected TypeError'
except TypeError:
    pass

try:
    pow(2, base=2)
    assert False, 'expected TypeError'
except TypeError:
    pass
