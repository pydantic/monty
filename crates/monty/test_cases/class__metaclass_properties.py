# /// monty
# call-external = true
# ///
events = []


class Meta(type):
    @property
    def hook(cls):
        return lambda key: (cls, add_ints(key, 1))

    @hook.setter
    def hook(cls, value):
        events.append((cls, add_ints(value, 2)))

    @hook.deleter
    def hook(cls):
        events.append((cls, 'deleted'))

    @property
    def __match_args__(cls):
        return ('hook',)

    @property
    def readonly(cls):
        return 42


class DerivedMeta(Meta):
    pass


class C(metaclass=DerivedMeta):
    hook = 'shadowed'


C.hook = 1
setattr(C, 'hook', 2)
del C.hook
assert events == [(C, 3), (C, 4), (C, 'deleted')]
assert C.hook(5) == (C, 6)
assert getattr(C, 'hook')(6) == (C, 7)
assert C().hook == 'shadowed'

try:
    C.readonly = 1
    assert False, 'expected AttributeError'
except AttributeError as exc:
    assert str(exc) == "property 'readonly' of 'DerivedMeta' object has no setter"
assert C.readonly == 42

match C():
    case C(value):
        assert value == 'shadowed'
    case _:
        assert False, 'expected positional class pattern'
