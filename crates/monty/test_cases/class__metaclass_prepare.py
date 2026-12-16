from __future__ import annotations

events = []
saved = []


class Base:
    def __init_subclass__(cls, **kw):
        events.append(('init', cls, kw))


class Meta(type):
    @classmethod
    def __prepare__(mcls, name, bases, **kw):
        events.append(('prepare', mcls, name, bases, kw))
        ns = super().__prepare__(name, bases, **kw)
        ns.update(seed=3, len=lambda x: 7)
        saved.append(ns)
        return ns


class SubMeta(Meta):
    pass


class C(Base, metaclass=SubMeta, option=4):
    seed = seed + 2
    observed = saved[-1]['seed']
    ns = locals()
    count = len(())
    del seed
    gone = 'seed' not in locals()


assert events == [('prepare', SubMeta, 'C', (Base,), {'option': 4}), ('init', C, {'option': 4})]
assert C.ns is saved[0] and C.observed == 5 and C.count == 7 and C.gone
assert 'seed' not in saved[0] and not hasattr(C, 'seed')
saved[0]['observed'] = -1
assert C.observed == 5


class Child(C):
    result = seed


assert Child.result == 3 and events[-2] == ('prepare', SubMeta, 'Child', (C,), {})


# A callable on the metaclass's metaclass can consume a non-dict namespace.
class Mapping:
    def __init__(self):
        self.data = {'source': 7}
        self.writes = []

    def __getitem__(self, key):
        return self.data[key]

    def __setitem__(self, key, value):
        self.writes.append(key)
        self.data[key] = value

    def __delitem__(self, key):
        if key == 'protected':
            raise ValueError('blocked')
        del self.data[key]


class Factory(type):
    def __call__(cls, name, bases, ns, **kw):
        assert ns is saved[-1]
        return type(name, bases, ns.data)


class M(type, metaclass=Factory):
    def __prepare__(name, bases):  # pyright: ignore[reportSelfClsParameterName]
        ns = Mapping()
        saved.append(ns)
        return ns


class Tracked(metaclass=M):
    item = source
    item = item + 1
    del source
    names = locals()


ns = saved[-1]
assert Tracked.names is ns and Tracked.item == 8
assert ns.writes[:3] == ['__module__', '__qualname__', '__firstlineno__']
assert 'source' not in ns.data
assert [k for k in ns.writes if not k.startswith('__')] == ['item', 'item', 'names']


try:

    class Blocked(metaclass=M):
        protected = 1
        del protected

except NameError as exc:
    assert str(exc) == "name 'protected' is not defined"
else:
    assert False, 'expected NameError'


class Bad(type):
    @staticmethod
    def __prepare__(name, bases):
        return 42


try:

    class Invalid(metaclass=Bad):
        body = events.append('unexpected body')

except TypeError as exc:
    assert str(exc) == 'Bad.__prepare__() must return a mapping, not int'
else:
    assert False
assert 'unexpected body' not in events


annotations = {'existing': 'str'}


class AnnotatedMeta(type):
    @classmethod
    def __prepare__(mcls, name, bases):
        return {'__annotations__': annotations, 'captured': 'prepared'}


def make_class():
    captured = 'outer'

    class Inner(metaclass=AnnotatedMeta):
        field: int
        value = captured
        comprehension = [captured for _ in range(1)]

    return Inner


inner = make_class()
assert inner.__annotations__ is annotations and annotations == {'existing': 'str', 'field': 'int'}
assert inner.value == 'prepared' and inner.comprehension == ['outer']


def nested(__name__):
    class Plain:
        pass

    class Referenced:
        value = __name__

    return Plain, Referenced


plain, referenced = nested('captured')
assert plain.__module__ == __name__
assert referenced.__module__ == referenced.value == 'captured'

calls = []


class Missing:
    def __get__(self, instance, owner):
        calls.append(owner)
        raise AttributeError('missing hook')


class Fallback(type):
    __prepare__ = Missing()


class DefaultNamespace(metaclass=Fallback):
    value = 5


assert DefaultNamespace.value == 5 and calls == [Fallback]


class Raises(type):
    @classmethod
    def __prepare__(cls, name, bases):
        raise KeyError(name)


try:

    class NeverCreated(metaclass=Raises):
        field = calls.append('body')

except KeyError as exc:
    assert exc.args == ('NeverCreated',)
else:
    assert False
assert calls == [Fallback]
