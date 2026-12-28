events = []


class Field:
    def __set_name__(self, owner, name):
        events.append(('set_name', owner, name))


class Base:
    def __init_subclass__(cls, *, label):
        events.append(('subclass', cls, label))


class Meta(type):
    @classmethod
    def __prepare__(mcls, name, bases, **kwargs):
        return {'prepared': True}

    def __new__(mcls, name, bases, ns, **kw):
        assert ('__classcell__' in ns) == (name == 'C')
        events.append(('new', mcls, name, ns.get('prepared')))
        ns['field'] = Field()
        cls = super().__new__(mcls, name, bases, ns, **kw)
        events.append(('return', cls))
        return cls


class SubMeta(Meta):
    pass


class C(Base, metaclass=SubMeta, label=1):
    def owner(self):
        return __class__


assert C().owner() is C
assert hasattr(C, '__classcell__') is False
assert events == [('new', SubMeta, 'C', True), ('set_name', C, 'field'), ('subclass', C, 1), ('return', C)]
events.clear()
D = type('D', (C,), {}, label=2)
assert type(D) is SubMeta
assert events == [('new', SubMeta, 'D', None), ('set_name', D, 'field'), ('subclass', D, 2), ('return', D)]

events.clear()
E = type.__new__(SubMeta, 'E', (Base,), {}, label=3)
assert type(E) is SubMeta and events == [('subclass', E, 3)]


class Replaces(type):
    def __new__(mcls, *args, **kw):
        return args, kw

    def __init__(cls, *args, **kw):
        raise AssertionError('unrelated result does not need initialization')

    def mro(cls):
        raise AssertionError('no class was allocated')


assert Replaces(42, option=1) == ((42,), {'option': 1})


class Namespace:
    def __init__(self):
        self.items = {}

    def __getitem__(self, key):
        return self.items[key]

    def __setitem__(self, key, value):
        self.items[key] = value


class Converts(type):
    @classmethod
    def __prepare__(mcls, name, bases):
        return Namespace()

    def __new__(mcls, name, bases, ns):
        return type.__new__(mcls, name, bases, ns.items)


class Converted(metaclass=Converts):
    value = 42


assert Converted.value == 42 and type(Converted) is Converts


class Flexible(type):
    def __new__(mcls, *args, **kw):
        return type.__new__(mcls, 'Generated', (), {})


assert type(Flexible(1)) is Flexible
for args, kw, message in [
    ((), {}, 'type.__init__() takes 1 or 3 arguments'),
    ((1, 2), {}, 'type.__init__() takes 1 or 3 arguments'),
    ((1,), {'k': 2}, 'type.__init__() takes no keyword arguments'),
]:
    try:
        Flexible(*args, **kw)
    except TypeError as exc:
        assert str(exc) == message
    else:
        assert False

for args, message in [
    ((), 'type.__new__(): not enough arguments'),
    ((False,), 'type.__new__(X): X is not a type object (bool)'),
    ((dict,), 'type.__new__(dict): dict is not a subtype of type'),
    ((type, 1), 'type.__new__() takes exactly 3 arguments (1 given)'),
]:
    try:
        type.__new__(*args)
    except TypeError as exc:
        assert str(exc) == message
    else:
        assert False


class Lookup(type):
    pass


class Allocator(type, metaclass=Lookup):
    def __new__(mcls, name, bases, ns):
        return super().__new__(mcls, name, bases, ns)


class InheritsNative(type, metaclass=Lookup):
    pass


class Parent(metaclass=Allocator):
    pass


def intercepted(meta):
    def allocate(mcls, name, bases, ns):
        assert meta is mcls
        return name

    return allocate


Lookup.__new__ = property(intercepted)


class Intercepted(metaclass=Allocator):
    pass


assert Intercepted == 'Intercepted'
assert type('Child', (Parent,), {}) == 'Child'
assert Allocator.__new__(Allocator, 'Explicit', (), {}) == 'Explicit'
assert type(InheritsNative('Native', (), {})) is InheritsNative

Lookup.__new__ = staticmethod(lambda *args: 'shadowed')
assert type(Allocator('Own', (), {})) is Allocator
