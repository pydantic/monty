import gc


class Base:
    inherited: int = 7


class Child(Base):
    count = 1


# Move existing entries into the live dictionary, including a cycle and a dynamic name.
private = Child()
private.owner = private
name = 'dynamic_' + str(42)
setattr(private, name, [1])
private.temp = []
delattr(private, 'temp')
gc.collect()
live = getattr(private, '__dict__')
assert list(live) == ['owner', name]
assert live['owner'] is private
assert live[name] is getattr(private, name)
delattr(private, name)
assert name not in live
del private, live
gc.collect()

# Replacement and deletion also work before the first read.
first = Child()
first.self = first
second = Child()
second.self = second
delattr(second, '__dict__')
assert not hasattr(second, 'self')
second.x = []
first.__dict__ = second.__dict__
first.y = 3
assert first.x is second.x and second.y == 3
assert first.__dict__ is second.__dict__

obj = Child()
attrs = obj.__dict__
assert attrs is obj.__dict__
attrs['__class__'] = 1
assert obj.__class__ is Child
assert getattr(obj, '__class__') is Child
assert attrs.pop('__class__') == 1
attrs['value'] = 42
assert obj.value == 42
obj.value = 9
assert attrs == {'value': 9}

members = Child.__dict__
Child.count = 2
assert members['count'] == 2
assert 'inherited' not in members
assert callable(Base.__dict__['__annotate_func__'])
assert Child.__annotate__ is None
delattr(Child, 'count')
assert 'count' not in members
other = {'new': 3}
obj.__dict__ = other
assert obj.__dict__ is other
assert obj.new == 3
for invalid in [1, []]:
    try:
        setattr(obj, '__dict__', invalid)
    except TypeError as exc:
        assert str(exc) == f"__dict__ must be set to a dictionary, not a '{type(invalid).__name__}'"
    else:
        assert False, 'accepted a non-dictionary namespace'
    assert obj.__dict__ is other

delattr(obj, '__dict__')
assert obj.__dict__ == {}
assert attrs == {'value': 9}
assert other == {'new': 3}


# The class namespace is read-only even when accessed through the attribute itself.
for operation, args in [(setattr, ({},)), (delattr, ())]:
    try:
        operation(Child, '__dict__', *args)
    except AttributeError as exc:
        assert str(exc) == "attribute '__dict__' of 'type' objects is not writable"
    else:
        assert False, 'replaced or deleted a class namespace'


# The proxy is the only external reference to this class and its namespace.
def detached_namespace():
    class Local:
        value = 42

    Local.owner = Local
    return Local.__dict__


view = detached_namespace()
gc.collect()
view['owner'].value = 43
assert view['value'] == 43
del view
gc.collect()


Custom = type('Custom', (), {'__dict__': property(lambda self: 42)})
assert Custom().__dict__ == 42


class Override:
    @property
    def __class__(self):
        return Child


custom = Override()
custom.__dict__['__class__'] = 1
assert custom.__class__ is Child
assert type(custom) is Override


# === CPython TestType.test_namespace_order, using a regular dict ===
fields = {'a': 1, 'b': 2}
fields['a'] = fields.pop('a')
Ordered = type('Ordered', (), fields)
assert list(Ordered.__dict__.items())[:2] == [('b', 2), ('a', 1)]


# === CPython test_vicious_descriptor_nonsense ===
class CollidingKey:
    def __hash__(self):
        return hash('attr')

    def __eq__(self, other):
        try:
            delattr(Owner, 'attr')
        except AttributeError:
            pass
        return False


class Descriptor:
    def __get__(self, instance, owner):
        # Monty's attribute lookup skips non-string keys. Probe the dict directly to run __eq__.
        return instance.__dict__.get('attr', 1)


class Owner:
    attr = Descriptor()


record = Owner()
record.__dict__[CollidingKey()] = 0
assert record.attr == 1
assert not hasattr(record, 'attr')


# A data descriptor on the metaclass takes precedence over type's namespace view.
NamespaceMeta = type('NamespaceMeta', (type,), {'__dict__': property(lambda cls: cls.name)})


class WithMeta(metaclass=NamespaceMeta):
    name = 'custom'


assert WithMeta.__dict__ == 'custom'
