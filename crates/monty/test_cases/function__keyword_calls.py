# === Keyword arguments to a plain def, in any order ===
def f(a, b, c):
    return (a, b, c)


assert f(a=1, b=2, c=3) == (1, 2, 3)
assert f(c=3, a=1, b=2) == (1, 2, 3)
assert f(b=2, c=3, a=1) == (1, 2, 3)

# mixed positional and keyword
assert f(1, c=3, b=2) == (1, 2, 3)
assert f(1, 2, c=3) == (1, 2, 3)


# one parameter, and more parameters than fit inline
def g(x):
    return x


assert g(x='only') == 'only'


def many(a, b, c, d, e, f, g, h, i, j):
    return [a, b, c, d, e, f, g, h, i, j]


assert many(j=9, i=8, h=7, g=6, f=5, e=4, d=3, c=2, b=1, a=0) == list(range(10))
assert many(0, 1, 2, j=9, d=3, e=4, f=5, g=6, h=7, i=8) == list(range(10))


# === Argument expressions run left to right, as written ===
def order_check():
    seen = []

    def note(x):
        seen.append(x)
        return x

    assert f(c=note('c'), a=note('a'), b=note('b')) == ('a', 'b', 'c')
    assert seen == ['c', 'a', 'b']


order_check()


# === Heap values keep their identity ===
items = [1, 2]
mapping = {'k': 'v'}
result = f(c=mapping, a=items, b='text')
assert result[0] is items
assert result[2] is mapping
assert result == ([1, 2], 'text', {'k': 'v'})


# === Recursion through keyword calls ===
def countdown(n, acc):
    if n == 0:
        return acc
    return countdown(acc=acc + n, n=n - 1)


assert countdown(n=20, acc=0) == 210


# === Signatures that still use the general binder ===
def defaults(a, b=2, c=3):
    return (a, b, c)


def posonly(a, /, b, c):
    return (a, b, c)


def kwonly(a, *, b, c):
    return (a, b, c)


def var_kwargs(a, **rest):
    return (a, rest)


def var_args(*args, c):
    return (args, c)


def closure_maker():
    k = 'k'

    def inner(a, b):
        return (a, b, k)

    return inner


def gen(a, b):
    yield a
    yield b


assert defaults(c=30, a=1) == (1, 2, 30)
assert posonly(1, c=3, b=2) == (1, 2, 3)
assert kwonly(1, c=3, b=2) == (1, 2, 3)
assert var_kwargs(a=1, z=26) == (1, {'z': 26})
assert var_args(1, 2, c=3) == ((1, 2), 3)
assert closure_maker()(b=2, a=1) == (1, 2, 'k')
assert list(gen(b=2, a=1)) == [1, 2]

# === Argument errors match CPython ===
try:
    f(1, a=1, b=2)
    assert False, 'expected TypeError'
except TypeError as exc:
    assert str(exc) == "f() got multiple values for argument 'a'"

try:
    f(a=1, b=2, d=4)
    assert False, 'expected TypeError'
except TypeError as exc:
    assert str(exc) == "f() got an unexpected keyword argument 'd'"

try:
    f(a=1, b=2)
    assert False, 'expected TypeError'
except TypeError as exc:
    assert str(exc) == "f() missing 1 required positional argument: 'c'"

try:
    f(1, 2, 3, c=4)
    assert False, 'expected TypeError'
except TypeError as exc:
    assert str(exc) == "f() got multiple values for argument 'c'"

try:
    posonly(a=1, b=2, c=3)
    assert False, 'expected TypeError'
except TypeError as exc:
    assert str(exc) == "posonly() got some positional-only arguments passed as keyword arguments: 'a'"
