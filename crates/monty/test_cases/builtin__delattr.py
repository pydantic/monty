import math

# === delattr / del on objects without a __dict__ ===
# CPython uses the same AttributeError as setattr, not the shorter getattr form.
for obj, type_name in (
    (1, 'int'),
    (True, 'bool'),
    (1.5, 'float'),
    (None, 'NoneType'),
    ('a', 'str'),
    (b'a', 'bytes'),
    ([], 'list'),
    ((), 'tuple'),
    ({}, 'dict'),
    (range(1), 'range'),
):
    try:
        delattr(obj, 'x')
        assert False, 'expected AttributeError'
    except AttributeError as e:
        assert str(e) == f"'{type_name}' object has no attribute 'x' and no __dict__ for setting new attributes"

x = 1
try:
    del x.foo
    assert False, 'expected AttributeError'
except AttributeError as e:
    assert str(e) == "'int' object has no attribute 'foo' and no __dict__ for setting new attributes"


# === objects with a dict keep the short missing-attribute message ===
class C:
    pass


try:
    delattr(C(), 'y')
    assert False, 'expected AttributeError'
except AttributeError as e:
    assert str(e) == "'C' object has no attribute 'y'"


def f():
    pass


try:
    delattr(f, 'y')
    assert False, 'expected AttributeError'
except AttributeError as e:
    assert str(e) == "'function' object has no attribute 'y'"

try:
    delattr(math, 'y')
    assert False, 'expected AttributeError'
except AttributeError as e:
    assert str(e) == "'module' object has no attribute 'y'"

try:
    delattr(ValueError('x'), 'y')
    assert False, 'expected AttributeError'
except AttributeError as e:
    assert str(e) == "'ValueError' object has no attribute 'y'"

# === successful deletion still works ===
c = C()
c.x = 1
del c.x
assert not hasattr(c, 'x')
