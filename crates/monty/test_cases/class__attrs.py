# === class attribute assignment ===
class Point:
    kind = 'point'
    lst = [1, 2]

    def __init__(self, x):
        self.x = x

    def double(self):
        return self.x * 2


p = Point(3)
q = Point(4)

Point.count = 0
assert Point.count == 0
Point.count += 1
assert Point.count == 1
assert p.count == 1
assert q.count == 1

Point.kind = 'dot'
assert Point.kind == 'dot'
assert q.kind == 'dot'

# a function assigned to the class becomes a method (binds self)
Point.triple = lambda self: self.x * 3
assert p.triple() == 9

# setattr builtin on a class object
setattr(Point, 'via_setattr', 42)
assert Point.via_setattr == 42
assert p.via_setattr == 42

# === setattr/getattr on instances ===
setattr(p, 'x', 10)
assert p.x == 10
assert getattr(p, 'x') == 10
setattr(p, 'fresh', 'n')
assert p.fresh == 'n'
assert not hasattr(q, 'fresh'), 'instance attr not shared with other instances'

# Compile the reads after setattr so the stored names have no interned ID yet.
for field in [''.join(['xq', 'z']), ''.join(['a_long_computed', '_field_name'])]:
    setattr(p, field, q)
    assert eval('p.' + field) is q

assert Point(q).x is q

# === A computed name can also be the value, including during replacement ===
shared_name = ''.join(['shared', '_attribute'])
setattr(p, shared_name, shared_name)
assert getattr(p, shared_name) is shared_name
object.__setattr__(p, shared_name, shared_name)
assert getattr(p, shared_name) is shared_name
setattr(p, shared_name, 23)
shared_name = None
assert getattr(p, ''.join(['shared', '_attribute'])) == 23
assert hasattr(p, ''.join(['shared', '_attribute']))
assert not hasattr(q, ''.join(['shared', '_attribute'])), 'computed name is instance-local'

# === unbound method access with explicit self ===
assert Point.double(p) == 20
assert Point.double(q) == 8

# === instance attr shadowing a class variable ===
q.kind = 'special'
assert q.kind == 'special'
assert Point.kind == 'dot'
assert p.kind == 'dot'

# === method reassigned on an instance ===
# an instance-dict function is NOT bound (same as CPython): called with no args
p.double = lambda: 'shadowed'
assert p.double() == 'shadowed'
assert q.double() == 8

# === mutable class variable mutated through an instance ===
# `q.lst += [9]` mutates the shared list in place AND creates an instance
# attr referencing the same list (CPython augmented-assignment semantics)
q.lst += [9]
assert Point.lst == [1, 2, 9]
assert p.lst == [1, 2, 9]
assert q.lst is Point.lst
Point.lst.append(7)
assert q.lst == [1, 2, 9, 7]

# === obj.__class__ ===
assert p.__class__ is Point
assert Point(0).__class__ is Point
assert p.__class__.__name__ == 'Point'
assert type(p) is p.__class__
# calling `obj.__class__(...)` constructs a new instance, both when accessed as
# a value first and when called directly (the two must be consistent)
cls = p.__class__
assert cls(5).x == 5
assert p.__class__(6).x == 6
assert p.__class__(7).__class__ is Point


# Read at one bytecode site across different layouts, deletions and class changes.
class Fields:
    x = 'class'


def read_x(obj):
    return obj.x


left = Fields()
left.x = 1
left.y = 2
right = Fields()
right.y = 3
right.x = 4
for _ in range(3):
    assert read_x(left) == 1
    assert read_x(right) == 4

right.x = left
assert read_x(right) is left
del right.x
assert read_x(right) == 'class'
right.x = 5
assert read_x(right) == 5
assert read_x(Fields()) == 'class'
assert read_x(left) == 1
Fields.x = property(lambda obj: obj.y)
assert read_x(left) == 2
assert read_x(right) == 3


# === __doc__ ===
class Documented:
    """the docs"""

    x = 1


class Undocumented:
    pass


class ExplicitDoc:
    __doc__ = 'explicit'


class OverriddenDoc:
    """original"""

    __doc__ = 'overridden'


assert Documented.__doc__ == 'the docs'
assert Documented().__doc__ == 'the docs'
assert Undocumented.__doc__ is None
assert Undocumented().__doc__ is None
assert ExplicitDoc.__doc__ == 'explicit'
assert OverriddenDoc.__doc__ == 'overridden'


class DocRead:
    "doc"

    y = __doc__


assert DocRead.y == 'doc'


# === __name__ ===
class NamedBar:
    __name__ = 'bar'


assert NamedBar.__name__ == 'NamedBar'
assert NamedBar().__name__ == 'bar'

# `__name__` is always a plain str, so calling it raises the same TypeError
# CPython gives for calling any non-callable str, not an AttributeError.
try:
    NamedBar.__name__()
    assert False, 'expected calling __name__ to fail'
except TypeError as exc:
    assert str(exc) == "'str' object is not callable"

# === type-object attribute errors ===
try:
    Point.nope
    assert False, 'expected attribute get to fail'
except AttributeError as exc:
    assert str(exc) == "type object 'Point' has no attribute 'nope'"
try:
    Point.nope(1)
    assert False, 'expected attribute call to fail'
except AttributeError as exc:
    assert str(exc) == "type object 'Point' has no attribute 'nope'"


# === keyword args to a class without __init__ ===
class Empty:
    pass


try:
    Empty(k=1)
    assert False, 'expected keyword construction to fail'
except TypeError as exc:
    assert str(exc) == 'Empty() takes no arguments'


# === walrus in a lambda body inside a class (binds in the lambda scope) ===
class WithLambda:
    f = lambda self: (z := 3) + 1


assert WithLambda().f() == 4

# === reference cycle through the class namespace ===
Point.self_ref = Point
assert Point.self_ref is Point
Point.self_ref = None
assert Point.self_ref is None


# Two objects of the same type can have different sets and orders of fields.
class Layout:
    pass


class OtherLayout:
    pass


first_layout = Layout()
second_layout = Layout()
first_layout.x = left
first_layout.y = right
second_layout.x = right
assert not hasattr(second_layout, 'y')
second_layout.z = left
second_layout.y = left
assert second_layout.z is first_layout.x
assert second_layout.x is first_layout.y
assert first_layout.y is right
del first_layout.x
assert first_layout.y is right
first_layout.x = second_layout
assert first_layout.x is second_layout

third_layout = Layout()
third_layout.x = second_layout
third_layout.y = left
third_layout.__class__ = OtherLayout
assert third_layout.x is second_layout
assert third_layout.y is left

# Keep the earlier references accessible after exceeding 32 fields.
wide = OtherLayout()
for field_number in range(34):
    exec('wide.column_' + str(field_number) + ' = left')
assert wide.column_0 is wide.column_33 is left
wide.column_1 = right
del wide.column_2
assert wide.column_1 is right and not hasattr(wide, 'column_2')

# The fourth field can be overwritten before the fifth moves the references.
four = Layout()
four.a = left
four.b = right
four.c = second_layout
four.d = four
four.a = right
four.e = left
assert four.a is four.b is right
assert four.c is second_layout
assert four.d is four
assert four.e is left
four.f = four.d
del four.a
assert four.b is right
assert four.d is four.f is four
assert four.e is left
