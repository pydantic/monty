class Base:
    inherited = 7


class Child(Base):
    count = 1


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
delattr(Child, 'count')
assert 'count' not in members
other = {'new': 3}
obj.__dict__ = other
assert obj.__dict__ is other
assert obj.new == 3
delattr(obj, '__dict__')
assert obj.__dict__ == {}
assert attrs == {'value': 9}
assert other == {'new': 3}


class Custom:
    @property
    def __dict__(self):  # pyright: ignore[reportIncompatibleVariableOverride]
        return 42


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
class NamespaceMeta(type):
    @property
    def __dict__(cls):  # pyright: ignore[reportIncompatibleVariableOverride]
        return cls.name


class WithMeta(metaclass=NamespaceMeta):
    name = 'custom'


assert WithMeta.__dict__ == 'custom'
