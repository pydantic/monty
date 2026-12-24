from collections import namedtuple

events = []


class Meta(type):
    def __call__(cls, value, *, scale=1):
        events.append(('call', cls))
        return super().__call__(value * scale)


class ChildMeta(Meta):
    pass


class C(metaclass=ChildMeta):
    def __new__(cls, value):
        events.append(('new', cls, value))
        return object.__new__(cls)

    def __init__(self, value):
        events.append(('init', type(self), value))

    def __call__(self):
        return 42


obj = C(3, scale=4)
assert events == [('call', C), ('new', C, 12), ('init', C, 12)]
assert C.__call__(obj) == obj() == 42
events.clear()
assert type(type.__call__(C, 5)) is C
assert events == [('new', C, 5), ('init', C, 5)]


class D(metaclass=ChildMeta):
    def __init__(self, value):
        self.value = value


saved = D.__call__
assert saved(4, scale=2).value == 8
assert D.__call__(5, scale=3).value == 15
assert type.__call__(int, '21') == int.__call__('21') == 21
assert type.__call__(type, obj) is C

Meta.__call__ = staticmethod(lambda x: x + 1)
assert C(9) == D(9) == 10
Meta.__call__ = classmethod(lambda mcls, x: (mcls, x))
assert C(7) == (ChildMeta, 7)


class Getter:
    def __get__(self, obj, owner):
        assert obj is C and owner is ChildMeta
        return lambda x: (obj, x)


Meta.__call__ = Getter()
assert C('hook') == (C, 'hook')
assert C.__call__(obj) == 42
Meta.__call__ = property(lambda cls: lambda x: (cls, x))
assert C('hook') == C.__call__('hook') == (C, 'hook')

Meta.__call__ = type.__call__
assert type(C(4)) is C


def reject(cls):
    raise ValueError(cls.__name__)


Meta.__call__ = reject
try:
    C()
except ValueError as exc:
    assert str(exc) == 'C'
else:
    assert False

Meta.__call__ = None
try:
    C()
except TypeError:
    pass
else:
    assert False


class Mixin:
    def __init__(self):
        raise AssertionError('type.__init__ takes precedence')

    def mro(self):
        raise AssertionError('type.mro takes precedence')

    def __call__(self):
        return 10


class Late(type, Mixin):
    pass


class Default(metaclass=Late):
    pass


assert type(Default()) is Default
assert type(Default.__call__()) is Default
assert type(Late.__call__(Default)) is Default


class Factory(type):
    def __call__(cls, name, bases, namespace):
        namespace['tag'] = name
        return super().__call__(name, bases, namespace)


class Tag(type, metaclass=Factory):
    pass


class Tagged(metaclass=Tag):
    pass


assert type(Tagged) is Tag and Tagged.tag == 'Tagged'

Point = namedtuple('Point', ['x'])
assert type.__call__(Point, 7) == Point.__call__(7) == getattr(Point, '__call__')(7) == (7,)
