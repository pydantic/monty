import functools


# === Rebinding a method on the class after it has been called ===
class A:
    def m(self):
        return 'old'


def new_m(self):
    return 'new'


a = A()
results = []
for i in range(3):
    results.append(a.m())
A.m = new_m
for i in range(3):
    results.append(a.m())
assert results == ['old', 'old', 'old', 'new', 'new', 'new']

# setattr() on the class
setattr(A, 'm', lambda self: 'lambda')
assert a.m() == 'lambda'

# === Replacing a method with a data attribute ===
A.m = 5
try:
    a.m()
    assert False, 'expected TypeError'
except TypeError as exc:
    assert str(exc) == "'int' object is not callable"

# a non-function class attribute is called unbound
A.m = len
assert a.m([1, 2]) == 2


# === An instance attribute shadows a warm method ===
class B:
    def m(self):
        return 'method'


b = B()
assert b.m() == 'method'
b.m = lambda: 'instance'
assert b.m() == 'instance'
assert B().m() == 'method'


# === A method that rebinds itself while running ===
class C:
    def m(self):
        C.m = C.second
        return 'first'

    def second(self):
        return 'second'


c = C()
assert [c.m(), c.m(), c.m()] == ['first', 'second', 'second']


# === Each class statement makes a new class, even at the same call site ===
def make(n):
    class D:
        def m(self):
            return n

    return D()


assert [make(n).m() for n in range(20)] == list(range(20))

# classes freed between calls must not leak their methods into new ones
values = []
for n in range(20):

    class E:
        def m(self):
            return n * 2

    values.append(E().m())
assert values == [n * 2 for n in range(20)]

# === Classes made with type() ===
F = type('F', (), {'m': lambda self: 'f'})
G = type('G', (), {'m': lambda self: 'g'})
assert [F().m(), G().m(), F().m()] == ['f', 'g', 'f']
F.m = lambda self: 'f2'
assert [F().m(), G().m()] == ['f2', 'g']


# === Method kinds that bind self: closures, defaults and partial ===
def outer():
    k = 10

    def closure(self):
        return k

    return closure


def with_default(self, x=3):
    return x


def plain(self, x, y):
    return (x, y)


class H:
    cl = outer()
    df = with_default
    pt = functools.partial(plain, y=2)


h = H()
for _ in range(2):
    assert h.cl() == 10
    assert h.df() == 3
    assert h.pt(1) == (1, 2)
H.cl = with_default
assert h.cl() == 3


# === Many classes and names at one call site ===
classes = [type('K' + str(i), (), {'m': (lambda i: lambda self: i)(i)}) for i in range(300)]
instances = [cls() for cls in classes]
assert [obj.m() for obj in instances] == list(range(300))
assert [obj.m() for obj in instances] == list(range(300))


# === Missing methods are reported after a class change ===
class M:
    pass


m = M()
try:
    m.go()
    assert False, 'expected AttributeError'
except AttributeError as exc:
    assert str(exc) == "'M' object has no attribute 'go'"
M.go = lambda self: 'go'
assert m.go() == 'go'


# === Rebinding a base method is seen through a warm subclass ===
class Base:
    def m(self):
        return 'base'


class Mid(Base):
    pass


class Leaf(Mid):
    pass


leaf = Leaf()
assert [leaf.m(), leaf.m()] == ['base', 'base']
Base.m = lambda self: 'base2'
assert leaf.m() == 'base2'

# an override added to an intermediate class takes precedence
Mid.m = lambda self: 'mid'
assert leaf.m() == 'mid'
assert Base().m() == 'base2'

# an override added to the leaf class itself
Leaf.m = lambda self: 'leaf'
assert [leaf.m(), Mid().m(), Base().m()] == ['leaf', 'mid', 'base2']


# === Diamond inheritance follows the MRO ===
class Top:
    def m(self):
        return 'top'


class Left(Top):
    pass


class Right(Top):
    def m(self):
        return 'right'


class Bottom(Left, Right):
    pass


bottom = Bottom()
assert [bottom.m(), bottom.m()] == ['right', 'right']
Left.m = lambda self: 'left'
assert bottom.m() == 'left'


# === A warm method replaced by a property ===
class P:
    def m(self):
        return 'method'


p = P()
assert p.m() == 'method'
P.m = property(lambda self: lambda: 'property')
assert p.m() == 'property'


# === A functools.cache method ===
class Q:
    @functools.cache
    def m(self):
        return 'cached'


q = Q()
assert [q.m(), q.m()] == ['cached', 'cached']


# === A data descriptor added to a base after warm reads and writes ===
class DBase:
    pass


class DLeaf(DBase):
    pass


d = DLeaf()
for i in range(3):
    d.x = i
    assert d.x == i
stored = []
DBase.x = property(lambda self: 'prop', lambda self, v: stored.append(v))
assert d.x == 'prop'
d.x = 5
assert stored == [5]

# replacing the descriptor with a plain value exposes the instance value again
DBase.x = 'plain'
assert d.x == 2
