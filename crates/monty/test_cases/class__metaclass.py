class M(type):
    pass


class N(M):
    pass


class Other(type):
    pass


class A(metaclass=M):
    pass


class B(metaclass=N):
    pass


class D(metaclass=Other):
    pass


class C(A, B, metaclass=M):
    pass


class Reversed(B, A):
    pass


class Child(C, metaclass=type):
    pass


assert type(C) is C.__class__ is type(Reversed) is type(Child) is N
assert isinstance(C, M) and isinstance(C, type)
assert type(C()) is C and not issubclass(C, M)
assert issubclass(N, type) and type(M) is type(type) is type
assert C.__bases__ == (A, B)
assert C.__mro__ == (C, A, B, object)
assert N.__mro__ == (N, M, type, object)
assert type(type('Dynamic', (A, B), {})) is N
assert type(M('Explicit', (), {})) is M
assert type(M('Promoted', (B,), {})) is N


class Both(M, Other):
    pass


class Joined(A, D, metaclass=Both):
    pass


assert type(Joined) is Both
assert isinstance(Joined, M) and isinstance(Joined, Other)
events = []
Conflict = 'old'
try:

    class Conflict(A, D):
        body = events.append('body')

except TypeError as exc:
    assert 'metaclass conflict' in str(exc)
else:
    assert False
assert Conflict == 'old' and events == []


def mark(label, value):
    events.append(label)
    return value


class Base:
    def __init_subclass__(cls, **kw):
        events.append(kw)


class Field:
    def __set_name__(self, owner, name):
        events.append((type(owner), name))


def decorate(cls):
    events.append('decorate')
    return cls


@mark('decorator', decorate)
class WithKeywords(mark('base', Base), before=mark('before', 1), metaclass=mark('meta', M), after=mark('after', 2)):
    field = mark('body', Field())

    def owner(self):
        return __class__


assert WithKeywords().owner() is WithKeywords
assert events == [
    'decorator',
    'base',
    'before',
    'meta',
    'after',
    'body',
    (M, 'field'),
    {'before': 1, 'after': 2},
    'decorate',
]

try:

    class Duplicate(A, A):
        value = events.append('duplicate body')

except TypeError as exc:
    assert 'duplicate base class' in str(exc)
else:
    assert False
assert events[-1] == 'duplicate body'


for args in ((), (3,), ('Name', ())):
    try:
        M(*args)
    except TypeError as exc:
        assert str(exc) == f'type.__new__() takes exactly 3 arguments ({len(args)} given)'
    else:
        assert False

try:
    object.__new__(M)
except TypeError as exc:
    assert str(exc) == 'object.__new__(M) is not safe, use M.__new__()'
else:
    assert False


obj = A()
for assign in (setattr, object.__setattr__):
    try:
        assign(obj, '__class__', M)
    except TypeError as exc:
        assert str(exc) == "__class__ assignment: 'M' object layout differs from 'A'"
    else:
        assert False
    assert type(obj) is A

obj.__class__ = B
assert type(obj) is B


class Prepared(type):
    @classmethod
    def __prepare__(mcls, name, bases):
        raise AssertionError('direct construction already has a namespace')


Direct = Prepared('Direct', (), {'field': 42})
assert type(Direct) is Prepared and Direct.field == 42
assert type(type('Inherited', (Direct,), {})) is Prepared
