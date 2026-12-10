# === Function __defaults__ and __kwdefaults__ ===


# No defaults
def f_none(a, b):
    return a + b


assert f_none.__defaults__ is None
assert f_none.__kwdefaults__ is None


# Positional-or-keyword defaults
def f_pos(a, b=10, c='hello'):
    return a, b, c


assert f_pos.__defaults__ == (10, 'hello')
assert f_pos.__kwdefaults__ is None


# Positional-only + positional-or-keyword defaults
def f_posonly(a=1, b=2, /, c=3):
    return a, b, c


assert f_posonly.__defaults__ == (1, 2, 3)
assert f_posonly.__kwdefaults__ is None


# Keyword-only without defaults
def f_kw_req(*, a, b):
    return a, b


assert f_kw_req.__defaults__ is None
assert f_kw_req.__kwdefaults__ is None


# Keyword-only with mixed required and default parameters
def f_kw_mix(*, a=1, b, c='three', d):
    return a, b, c, d


assert f_kw_mix.__defaults__ is None
assert f_kw_mix.__kwdefaults__ == {'a': 1, 'c': 'three'}
assert list(f_kw_mix.__kwdefaults__) == ['a', 'c']


# Combined positional-only, pos-or-kw, *args, kw-only, **kwargs
def f_all(a, b=2, /, c=3, *args, d, e=5, f=6, **kwargs):
    return a, b, c, args, d, e, f, kwargs


assert f_all.__defaults__ == (2, 3)
assert f_all.__kwdefaults__ == {'e': 5, 'f': 6}
assert list(f_all.__kwdefaults__) == ['e', 'f']


# Lambdas
lam1 = lambda x, y=42: x + y
assert lam1.__defaults__ == (42,)
assert lam1.__kwdefaults__ is None

lam2 = lambda *, k='v': k
assert lam2.__defaults__ is None
assert lam2.__kwdefaults__ == {'k': 'v'}


# Closures with and without defaults
def make_closure(scale):
    def inner(x, offset=10, *, round_to=2):
        return (x * scale + offset, round_to)

    def no_def(x):
        return x * scale

    return inner, no_def


cl, cl_no_def = make_closure(3)
assert cl.__defaults__ == (10,)
assert cl.__kwdefaults__ == {'round_to': 2}
assert cl_no_def.__defaults__ is None
assert cl_no_def.__kwdefaults__ is None


# Mutable defaults preserve identity inside __defaults__ and __kwdefaults__
shared_list = [1, 2]
shared_dict = {'x': 9}


def f_mut(a=shared_list, *, b=shared_dict):
    return a, b


assert f_mut.__defaults__[0] is shared_list  # pyright: ignore[reportOptionalSubscript]
assert f_mut.__kwdefaults__['b'] is shared_dict  # pyright: ignore[reportOptionalSubscript]


# Methods via class, instance (bound method), classmethod, staticmethod
class C:
    def m(self, a=1, *, b=2):
        return a, b

    @classmethod
    def cm(cls, a=10, *, b=20):
        return a, b

    @staticmethod
    def sm(a=100, *, b=200):
        return a, b


assert C.m.__defaults__ == (1,)
assert C.m.__kwdefaults__ == {'b': 2}
assert C().m.__defaults__ == (1,)
assert C().m.__kwdefaults__ == {'b': 2}
assert C.cm.__defaults__ == (10,)
assert C.cm.__kwdefaults__ == {'b': 20}
assert C().cm.__defaults__ == (10,)
assert C().cm.__kwdefaults__ == {'b': 20}
assert C.sm.__defaults__ == (100,)
assert C.sm.__kwdefaults__ == {'b': 200}
assert C().sm.__defaults__ == (100,)
assert C().sm.__kwdefaults__ == {'b': 200}


# Functions created via exec() with explicit globals (FunctionDefaults with empty or non-empty defaults)
ns = {}
exec('def e_none(x):\n    return x\ndef e_def(x=7, *, y=8):\n    return x + y', {}, ns)
assert ns['e_none'].__defaults__ is None
assert ns['e_none'].__kwdefaults__ is None
assert ns['e_def'].__defaults__ == (7,)
assert ns['e_def'].__kwdefaults__ == {'y': 8}


# Calling a callable stored as a default via f.__defaults__ still fails (tuple is not callable),
# and calling a non-existent attribute via f.unknown() raises AttributeError
try:
    f_all.__defaults__()  # pyright: ignore[reportOptionalCall]
    assert False, 'expected TypeError'
except TypeError as exc:
    assert str(exc) == "'tuple' object is not callable"

try:
    f_all.__kwdefaults__()  # pyright: ignore[reportOptionalCall]
    assert False, 'expected TypeError'
except TypeError as exc:
    assert str(exc) == "'dict' object is not callable"

try:
    C().m.__defaults__()  # pyright: ignore[reportOptionalCall]
    assert False, 'expected TypeError'
except TypeError as exc:
    assert str(exc) == "'tuple' object is not callable"


# getattr() and hasattr()
assert hasattr(f_all, '__defaults__')
assert hasattr(f_all, '__kwdefaults__')
assert getattr(f_all, '__defaults__') == (2, 3)
assert getattr(f_all, '__kwdefaults__') == {'e': 5, 'f': 6}
assert getattr(f_none, '__defaults__') is None
assert getattr(f_none, '__kwdefaults__') is None

# === Computed names across function representations ===
defaults_attr = ''.join(['__de', 'faults__'])
kwdefaults_attr = ''.join(['__kw', 'defaults__'])
assert getattr(f_none, defaults_attr) is None
assert getattr(f_mut, defaults_attr)[0] is shared_list
assert getattr(f_mut, kwdefaults_attr)['b'] is shared_dict
assert getattr(cl, defaults_attr) == (10,)
assert getattr(cl, kwdefaults_attr) == {'round_to': 2}
assert getattr(C().m, defaults_attr) == (1,)
assert getattr(C().cm, kwdefaults_attr) == {'b': 20}
assert getattr(ns['e_def'], defaults_attr) == (7,)


# Builtin functions do not have __defaults__ or __kwdefaults__
for attr in ('__defaults__', '__kwdefaults__'):
    assert not hasattr(len, attr)
    try:
        getattr(len, attr)
        assert False, 'expected AttributeError'
    except AttributeError as exc:
        assert str(exc) == f"'builtin_function_or_method' object has no attribute '{attr}'"
