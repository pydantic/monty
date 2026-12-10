# /// monty
# gc-interval = 1
# ///

from collections import defaultdict
from datetime import date, datetime


# === Cooperative lookup uses the receiver's MRO, not the defining class's bases ===
class Root:
    label = 'root'

    def __init__(self, value):
        super().__init__()
        self.value = value

    def order(self):
        return ['root']

    def read(self):
        return self.value


class Left(Root):
    label = 'left'

    def __init__(self, value):
        super().__init__(value + 1)

    def order(self):
        return ['left'] + super().order()

    def parent(self):
        return super()

    def captured_receiver(self, other, /):
        def capture():
            return self

        self = other
        make_proxy = super
        return make_proxy().read(), capture().value

    def nested(self):
        def read_parent(receiver):
            return super().read()

        return read_parent(self)

    def indirect(self, factory):
        assert __class__ is Left
        return factory(*()).read()

    def shadowed(self, super):
        return super()


class Right(Root):
    label = 'right'

    def __init__(self, value):
        super().__init__(value * 2)

    def order(self):
        return ['right'] + super().order()


class Diamond(Left, Right):
    def __new__(cls, value):
        return super().__new__(cls)


instance = Diamond(4)
instance.label = 'instance'
assert instance.value == 10
assert instance.order() == ['left', 'right', 'root']
assert instance.captured_receiver(Diamond(5)) == (12, 12)
assert instance.nested() == 10
assert instance.indirect(super) == 10
assert instance.shadowed(lambda: 'shadowed') == 'shadowed'
proxy = instance.parent()
assert type(proxy) is super
assert proxy.__class__ is super
assert proxy.__thisclass__ is Left
assert proxy.__self__ is instance
assert proxy.__self_class__ is Diamond
assert repr(proxy) == "<super: <class 'Left'>, <Diamond object>>"
assert proxy.label == 'right'
Right.label = 'new right'
assert proxy.label == 'new right'
read = proxy.read
assert read() == 10
assert super(Left, Diamond).read(instance) == 10
assert super(*[Right, instance]).label == 'root'
assert super(Left).__self__ is None
assert super(Left, None).__self_class__ is None


# === Heap-backed names and dynamically created classes ===
base_name = ''.join(['DynamicSuper', 'BaseClass'])
child_name = ''.join(['DynamicSuper', 'ChildClass'])
attribute_name = ''.join(['dynamic_super', '_attribute_name'])
DynamicBase = type(base_name, (), {attribute_name: 41})
DynamicChild = type(child_name, (DynamicBase,), {})
dynamic_instance = DynamicChild()
dynamic_proxy = super(DynamicChild, dynamic_instance)
assert getattr(dynamic_proxy, attribute_name) == 41
assert dynamic_proxy.__thisclass__.__name__ is child_name
assert dynamic_proxy.__self_class__.__name__ is child_name
assert DynamicChild.__bases__[0].__name__ is base_name
setattr(dynamic_instance, attribute_name, 99)
assert getattr(dynamic_proxy, attribute_name) == 41
setattr(DynamicBase, attribute_name, 42)
assert getattr(dynamic_proxy, attribute_name) == 42

method_name = ''.join(['__init', '_subclass__'])
saved_hook = getattr(super(defaultdict, defaultdict), method_name)
assert saved_hook() is None


# === Native methods use the defining type's implementation ===
dt = datetime(2026, 8, 24, 12, 34)
assert super(datetime, dt).isoformat() == '2026-08-24'
assert super(datetime, datetime).isoformat(dt) == '2026-08-24'
saved_isoformat = super(datetime, dt).isoformat
assert saved_isoformat.__self__ is dt
assert saved_isoformat() == '2026-08-24'
assert super(datetime, datetime).isoformat is date.isoformat

# The inherited class method binds to defaultdict, not dict.
for receiver in (defaultdict, defaultdict()):
    result = super(defaultdict, receiver).fromkeys(['key'], 1)
    assert type(result) is defaultdict
    assert result == {'key': 1}
    factory = super(defaultdict, receiver).fromkeys
    assert factory.__self__ is defaultdict
    assert type(factory(['key'], 1)) is defaultdict


# === Class-bound super passes the most-derived class to the next hook ===
hooks = []


class First:
    def __init_subclass__(cls, **kwargs):
        hooks.append(('first', cls.__name__))
        super().__init_subclass__(**kwargs)


class Second:
    def __init_subclass__(cls, *, tag, **kwargs):
        hooks.append((tag, cls.__name__))
        super().__init_subclass__(**kwargs)


class Both(First, Second, tag='second'):
    pass


assert hooks == [('first', 'Both'), ('second', 'Both')]


# === Descriptors see the most-derived owner and bypass instance attributes ===
class Describe:
    def __get__(self, obj, owner):
        return lambda value, *, suffix: (obj, owner, value, suffix)


class DescriptorBase:
    describe = Describe()

    @property
    def label(self):
        return self.name


class DescriptorMiddle(DescriptorBase):
    pass


class DescriptorLeaf(DescriptorMiddle):
    name = 'leaf'


leaf = DescriptorLeaf()
leaf.describe = 'shadowed'
for receiver, descriptor_instance in ((leaf, leaf), (DescriptorLeaf, None)):
    descriptor_proxy = super(DescriptorMiddle, receiver)
    assert descriptor_proxy.describe(1, suffix='direct') == (descriptor_instance, DescriptorLeaf, 1, 'direct')
    bound = descriptor_proxy.describe
    assert bound(2, suffix='saved') == (descriptor_instance, DescriptorLeaf, 2, 'saved')

assert super(DescriptorMiddle, leaf).label == 'leaf'
assert type(super(DescriptorMiddle, DescriptorLeaf).label) is property


# === A saved proxy retains its receiver, and can participate in a cycle ===
def discard_cycle():
    obj = Diamond(2)
    obj.proxy = obj.parent()
    return obj.proxy.read()


assert discard_cycle() == 6
assert Diamond(3).parent().read() == 8


# === Invalid calls ===
def no_class(receiver):
    return super()


class Invalid:
    def only_varargs(*args):
        return super()

    def local_class(self):
        __class__ = Invalid
        assert __class__ is Invalid
        return super()

    def cleared_receiver(self):
        try:
            raise ValueError
        except ValueError as self:
            pass
        return super()


def call_with_class_cell(initialize):
    def make_proxy(receiver):
        return super()

    if initialize:
        __class__ = 42
    return make_proxy(Invalid)


def no_args():
    return super()


for call, message in (
    (no_args, 'super(): no arguments'),
    (Invalid().only_varargs, 'super(): no arguments'),
    (lambda: no_class(instance), 'super(): __class__ cell not found'),
    (Invalid().local_class, 'super(): __class__ cell not found'),
    (Invalid().cleared_receiver, 'super(): arg[0] deleted'),
    (lambda: call_with_class_cell(False), 'super(): empty __class__ cell'),
    (lambda: call_with_class_cell(True), 'super(): __class__ is not a type (int)'),
):
    try:
        call()
        assert False, 'expected RuntimeError'
    except RuntimeError as exc:
        assert str(exc) == message

for call, message in (
    (lambda: super(Left, instance, instance), 'super() expected at most 2 arguments, got 3'),
    (lambda: super(type=Left), 'super() takes no keyword arguments'),
    (lambda: super(1), 'super() argument 1 must be a type, not int'),
    (lambda: super(Left, Root), 'super(type, obj): obj (type Root) is not an instance or subtype of type (Left).'),
    (
        lambda: super(Left, Root(0)),
        'super(type, obj): obj (instance of Root) is not an instance or subtype of type (Left).',
    ),
):
    try:
        call()
        assert False, 'expected TypeError'
    except TypeError as exc:
        assert str(exc) == message

try:
    proxy.missing(instance)
    assert False, 'expected AttributeError'
except AttributeError as exc:
    assert str(exc) == "'super' object has no attribute 'missing'"
