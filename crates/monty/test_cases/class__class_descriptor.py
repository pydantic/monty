events = []


class DescriptorMeta(type):
    def __get__(cls, obj, owner):
        return cls, obj, owner

    def __set__(cls, obj, value):
        events.append((cls, obj, value))

    def __delete__(cls, obj):
        events.append((cls, obj, 'deleted'))

    def __set_name__(cls, owner, name):
        events.append((cls, owner, name))


class Descriptor(metaclass=DescriptorMeta):
    pass


class Owner:
    field = Descriptor


assert Owner.field == (Descriptor, None, Owner)
obj = Owner()
assert obj.field == (Descriptor, obj, Owner)
obj.field = 1
del obj.field
assert events == [(Descriptor, Owner, 'field'), (Descriptor, obj, 1), (Descriptor, obj, 'deleted')]


class LateMeta(type):
    pass


class Late(metaclass=LateMeta):
    pass


class Container:
    field = Late


container = Container()
container.field = 2
LateMeta.__get__ = lambda cls, obj, owner: cls
assert container.field == 2
LateMeta.__set__ = lambda cls, obj, value: events.append(value)
assert container.field is Late
container.field = 3
assert events[-1] == 3
