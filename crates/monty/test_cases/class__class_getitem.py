from dataclasses import FrozenInstanceError


class Base:
    def __class_getitem__(cls, key):
        return cls, key

    def __getitem__(self, key):
        return 'instance', key


class Child(Base):
    pass


assert Base[int] == (Base, int)
assert Child[str, int] == (Child, (str, int))
assert Child.__class_getitem__('direct') == (Child, 'direct')
assert Child().__class_getitem__('bound') == (Child, 'bound')
assert Child()[1] == ('instance', 1)


class Delegating(Child):
    def __class_getitem__(cls, key):
        return super().__class_getitem__(key)


assert Delegating[int] == (Delegating, int)


class Explicit:
    @classmethod
    def __class_getitem__(cls, key):
        return cls, key


class Static:
    @staticmethod
    def __class_getitem__(key):
        return key


assert Explicit[1] == (Explicit, 1)
assert Static[2] == 2


class Receiver:
    def hook(self, key):
        return self, key


receiver = Receiver()


class Bound:
    __class_getitem__ = receiver.hook


assert Bound.__class_getitem__(1) == (receiver, 1)
assert Bound[2] == (receiver, 2)

# type() wraps a function in the copied namespace, leaving the original intact.
namespace = {'__class_getitem__': lambda cls, key: (cls, key)}
Dynamic = type('Dynamic', (), namespace)
assert Dynamic[3] == (Dynamic, 3)  # pyright: ignore[reportInvalidTypeArguments]
assert namespace['__class_getitem__'](None, 4) == (None, 4)

# Assignment after class creation does not implicitly wrap a function.
Dynamic.__class_getitem__ = lambda key: key
assert Dynamic[5] == 5  # pyright: ignore[reportInvalidTypeArguments]


class Meta(type):
    def __getitem__(cls, key):
        return 'meta', cls, key


class DerivedMeta(Meta):
    pass


class WithMeta(Base, metaclass=DerivedMeta):
    pass


assert WithMeta['x'] == ('meta', WithMeta, 'x')


class MetaHook(type):
    def __class_getitem__(cls, key):
        return cls, key


class ViaMeta(metaclass=MetaHook):
    pass


assert ViaMeta[6] == (MetaHook, 6)  # pyright: ignore[reportInvalidTypeArguments]
assert ViaMeta.__class_getitem__(6) == (MetaHook, 6)


class MetaProperty(type):
    @property
    def __class_getitem__(cls):
        return lambda key: ('property', cls, key)


class WithProperty(Base, metaclass=MetaProperty):
    pass


assert WithProperty[7] == ('property', WithProperty, 7)


class Disabled(Base):
    __class_getitem__ = None


try:
    Disabled[int]
    assert False, 'expected TypeError'
except TypeError as exc:
    assert str(exc) == "type 'Disabled' is not subscriptable"


class Broken:
    def __class_getitem__(cls, key):
        raise ValueError(key)


try:
    Broken['bad key']
    assert False, 'expected ValueError'
except ValueError as exc:
    assert str(exc) == 'bad key'


class BrokenHook:
    def __class_getitem__(cls, key):
        raise AttributeError('from hook')


try:
    BrokenHook[int]
    assert False, 'expected AttributeError'
except AttributeError as exc:
    assert str(exc) == 'from hook'


class Missing:
    def __init__(self, error):
        self.error = error

    def __get__(self, obj, owner):
        raise self.error('missing')


for error in (AttributeError, FrozenInstanceError):

    class Hidden:
        __class_getitem__ = Missing(error)

    try:
        Hidden[int]
        assert False, 'expected TypeError'
    except TypeError as exc:
        assert str(exc) == "type 'Hidden' is not subscriptable"
