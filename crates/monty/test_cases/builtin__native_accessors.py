# /// monty
# cpython-requires-decimal = true
# gc-interval = 1
# ///
from decimal import ROUND_DOWN, Context, Inexact

# === Member descriptors ===
z = 2 + 3j
real = complex.real
assert type(real).__name__ == 'member_descriptor'
assert real.__objclass__ is complex
assert real.__name__ == 'real'
assert not hasattr(real, 'fget'), 'native members do not expose Python property getters'
assert real.__qualname__ == 'complex.real'
assert real.__doc__ == 'the real part of a complex number'
assert complex.imag.__doc__ == 'the imaginary part of a complex number'
assert repr(real) == "<member 'real' of 'complex' objects>"
assert real.__get__(None, complex) is real
assert real.__get__(z) == 2.0
assert complex.imag.__get__(z, complex) == 3.0
try:
    real.__set__(z, [])
    assert False, 'expected a read-only member'
except AttributeError as exc:
    assert str(exc) == 'readonly attribute'
try:
    real.__delete__(z)
    assert False, 'expected a read-only member'
except AttributeError as exc:
    assert str(exc) == 'readonly attribute'
assert z.real == 2.0
try:
    real.__get__(1)
    assert False, 'expected a receiver error'
except TypeError as exc:
    assert str(exc) == "descriptor 'real' for 'complex' objects doesn't apply to a 'int' object"


# === A descriptor stored on a Python class still checks the receiver ===
class Holder:
    part = real


assert Holder.part is real
holder = Holder()
try:
    holder.part = 1
    assert False, 'expected a data descriptor to reject assignment'
except TypeError as exc:
    assert str(exc) == "descriptor 'real' for 'complex' objects doesn't apply to a 'Holder' object"

# === Writable getset descriptors ===
ctx = Context()
prec = Context.prec
assert type(prec).__name__ == 'getset_descriptor'
assert prec.__objclass__ is Context
assert repr(prec) == "<attribute 'prec' of 'decimal.Context' objects>"
for name, value in [('prec', 8), ('rounding', ROUND_DOWN), ('Emin', -10), ('Emax', 10), ('capitals', 0), ('clamp', 1)]:
    descriptor = getattr(Context, name)
    assert descriptor.__qualname__ == f'Context.{name}'
    assert descriptor.__doc__ is None
    descriptor.__set__(ctx, value)
    assert descriptor.__get__(ctx) == value
    assert getattr(ctx, name) == value
try:
    prec.__set__(ctx, 0)
    assert False, 'expected invalid precision'
except ValueError as exc:
    assert str(exc) == 'valid range for prec is [1, MAX_PREC]'
assert ctx.prec == 8
try:
    prec.__set__(1, [])
    assert False, 'expected a receiver error'
except TypeError as exc:
    assert str(exc) == "descriptor 'prec' for 'decimal.Context' objects doesn't apply to a 'int' object"
ctx.prec = 12
assert prec.__get__(ctx) == 12
try:
    ctx.prec([])
    assert False, 'expected a non-callable field'
except TypeError as exc:
    assert str(exc) == "'int' object is not callable"

# === Instance-only mappings ===
for name in ['flags', 'traps']:
    assert not hasattr(Context, name), 'mapping should only be visible on instances'
    mapping = getattr(ctx, name)
    replacement = {signal: mapping[signal] for signal in mapping}
    replacement[Inexact] = True
    setattr(ctx, name, replacement)
    assert mapping[Inexact] is True
    mapping[Inexact] = False
    assert getattr(ctx, name)[Inexact] is False
