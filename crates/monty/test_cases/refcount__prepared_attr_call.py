# Attribute calls keep the receiver and the selected target on the stack while the
# arguments run; every success and failure path must release both.
import math


def boom():
    raise ValueError('boom')


class Base:
    def m(self, *args, **kwargs):
        return args


class C(Base):
    def __init__(self):
        self.stored = lambda *args, **kwargs: None

    def m(self, *args, **kwargs):
        return super().m(*args, **kwargs)

    @classmethod
    def cm(cls, *args, **kwargs):
        return None

    @staticmethod
    def sm(*args, **kwargs):
        return None

    @property
    def prop(self):
        return self.stored


obj = C()
arg = [1]
lst = []
d = {}
pos = [arg, arg]
kw = {'k': arg}

# === success paths ===
for _ in range(3):
    lst.append(arg)
    lst.pop()
    lst.extend(*[[arg]])
    lst.clear()
    list.append(lst, arg)
    list[int].append(lst, arg)
    lst.clear()
    d.update(k=arg)
    d.get('k', arg)
    d.setdefault(*['z', arg])
    d.clear()
    math.floor(1.5)
    obj.m(arg)
    obj.m(arg, arg, arg)
    obj.m(k=arg)
    obj.m(arg, k=arg)
    obj.m(*pos)
    obj.m(**kw)
    obj.m(*pos, **kw)
    obj.m(arg, *pos, k2=arg, **kw)
    obj.cm(arg)
    obj.cm(*pos, **kw)
    obj.sm(arg)
    obj.sm(*pos, **kw)
    obj.stored(arg)
    obj.stored(*pos, **kw)
    obj.prop(arg)
    obj.prop(*pos, **kw)
    C.m(obj, arg)
    C.cm(arg)
    C.m(*[obj, arg])

# === an argument raises after the target was selected ===
calls = [
    lambda: lst.append(boom()),
    lambda: lst.append(arg, boom()),
    lambda: lst.extend(*boom()),
    lambda: d.update(k=boom()),
    lambda: d.update(**boom()),
    lambda: math.floor(boom()),
    lambda: obj.m(boom()),
    lambda: obj.m(arg, k=boom()),
    lambda: obj.m(*boom()),
    lambda: obj.m(*pos, **boom()),
    lambda: obj.cm(boom()),
    lambda: obj.cm(*pos, **boom()),
    lambda: obj.sm(boom()),
    lambda: obj.stored(boom()),
    lambda: obj.stored(*boom()),
    lambda: obj.prop(boom()),
    lambda: obj.prop(*pos, **boom()),
    lambda: C.m(obj, boom()),
    lambda: C.cm(*boom()),
]
for call in calls:
    try:
        call()
        assert False, 'expected ValueError'
    except ValueError as exc:
        assert str(exc) == 'boom'

# === the lookup or the call itself raises ===
failing = [
    (lambda: obj.missing(arg), AttributeError),
    (lambda: obj.missing(*pos, **kw), AttributeError),
    (lambda: lst.missing(arg), AttributeError),
    (lambda: math.missing(arg), AttributeError),
    (lambda: C.missing(arg), AttributeError),
    (lambda: lst.index(arg), ValueError),
    (lambda: lst.append(arg, arg), TypeError),
    (lambda: lst.append(*pos), TypeError),
    (lambda: lst.append(k=arg), TypeError),
    (lambda: obj.m(*5), TypeError),
    (lambda: obj.m(**5), TypeError),
    (lambda: obj.m(**{1: arg}), TypeError),
    (lambda: obj.m(k=arg, **kw), TypeError),
    (lambda: obj.cm(**{1: arg}), TypeError),
    (lambda: d.update(*pos, **{1: arg}), TypeError),
    (lambda: C.m(arg), TypeError),
]
for call, expected in failing:
    try:
        call()
        assert False, 'expected an exception'
    except expected:
        pass

del calls, failing, call
arg
# ref-counts={'arg': 5, 'obj': 1, 'lst': 1, 'd': 1, 'pos': 1, 'kw': 1, 'C': 3, 'Base': 2, 'math': 1}
