def f(*args, **kwargs):
    return args, kwargs


# === Multiple *args ===
assert f(*[1, 2], *[3, 4]) == ((1, 2, 3, 4), {})
assert f(0, *[1, 2], 3) == ((0, 1, 2, 3), {})
assert f(*[], *[1]) == ((1,), {})

# === Multiple **kwargs ===
assert f(**{'a': 1}, **{'b': 2}) == ((), {'a': 1, 'b': 2})
assert f(**{'a': 1}, b=2) == ((), {'a': 1, 'b': 2})
assert f(key='before', **{'a': 1}) == ((), {'key': 'before', 'a': 1})

# === Mixed ===
assert f(1, *[2, 3], **{'x': 4}) == ((1, 2, 3), {'x': 4})

# === Builtin callable with GeneralizedCall (Callable::Builtin path) ===
# max(*[1,2], *[3,4]) exercises the Callable::Builtin branch in compile_call GeneralizedCall
result = max(*[1, 2], *[3, 4])
assert result == 4

result = min(*[5, 3], *[7, 1])
assert result == 1

# Non-mapping ** operands use the same diagnostic for builtin types and exceptions.
try:
    list(**1)
    assert False, 'list with non-mapping **arg should raise TypeError'
except TypeError as e:
    assert e.args == ('Value after ** must be a mapping, not int',)

try:
    ValueError(**1)
    assert False, 'ValueError with non-mapping **arg should raise TypeError'
except TypeError as e:
    assert e.args == ('Value after ** must be a mapping, not int',)

try:
    list(a=1, **{'a': 2})
    assert False, 'list with duplicate **kwargs should raise TypeError'
except TypeError as e:
    assert e.args == ("list() got multiple values for keyword argument 'a'",)

# Builtin type constructors should also keep their public names in
# non-mapping **kwargs errors so compiler call metadata matches CPython.
try:
    bool(**1)
    assert False, 'bool with non-mapping **arg should raise TypeError'
except TypeError as e:
    assert e.args == ('Value after ** must be a mapping, not int',)

try:
    int(**1)
    assert False, 'int with non-mapping **arg should raise TypeError'
except TypeError as e:
    assert e.args == ('Value after ** must be a mapping, not int',)

try:
    float(**1)
    assert False, 'float with non-mapping **arg should raise TypeError'
except TypeError as e:
    assert e.args == ('Value after ** must be a mapping, not int',)

try:
    str(**1)
    assert False, 'str with non-mapping **arg should raise TypeError'
except TypeError as e:
    assert e.args == ('Value after ** must be a mapping, not int',)

try:
    bytes(**1)
    assert False, 'bytes with non-mapping **arg should raise TypeError'
except TypeError as e:
    assert e.args == ('Value after ** must be a mapping, not int',)

try:
    tuple(**1)
    assert False, 'tuple with non-mapping **arg should raise TypeError'
except TypeError as e:
    assert e.args == ('Value after ** must be a mapping, not int',)

try:
    dict(**1)
    assert False, 'dict with non-mapping **arg should raise TypeError'
except TypeError as e:
    assert e.args == ('Value after ** must be a mapping, not int',)

try:
    set(**1)
    assert False, 'set with non-mapping **arg should raise TypeError'
except TypeError as e:
    assert e.args == ('Value after ** must be a mapping, not int',)

try:
    frozenset(**1)
    assert False, 'frozenset with non-mapping **arg should raise TypeError'
except TypeError as e:
    assert e.args == ('Value after ** must be a mapping, not int',)

try:
    range(**1)
    assert False, 'range with non-mapping **arg should raise TypeError'
except TypeError as e:
    assert e.args == ('Value after ** must be a mapping, not int',)

try:
    slice(**1)
    assert False, 'slice with non-mapping **arg should raise TypeError'
except TypeError as e:
    assert e.args == ('Value after ** must be a mapping, not int',)

try:
    type(**1)
    assert False, 'type with non-mapping **arg should raise TypeError'
except TypeError as e:
    assert e.args == ('Value after ** must be a mapping, not int',)

try:
    property(**1)
    assert False, 'property with non-mapping **arg should raise TypeError'
except TypeError as e:
    assert e.args == ('Value after ** must be a mapping, not int',)

try:
    ValueError(a=1, **{'a': 2})
    assert False, 'ValueError with duplicate **kwargs should raise TypeError'
except TypeError as e:
    assert e.args == ("ValueError() got multiple values for keyword argument 'a'",)

# === Expression-based callable with GeneralizedCall (compile_call_args path) ===
# funcs[0](*[1,2], *[3,4]) exercises the GeneralizedCall branch in compile_call_args
funcs = [f]
result = funcs[0](*[1, 2], *[3, 4])
assert result == ((1, 2, 3, 4), {})

result = funcs[0](**{'a': 1}, **{'b': 2})
assert result == ((), {'a': 1, 'b': 2})

# === Named kwarg in GeneralizedCall (compile_generalized_call_body Named path) ===
# f(*[1,2], *[3], x=5): two *unpacks → GeneralizedCall; x=5 is a Named kwarg.
# This exercises the CallKwarg::Named arm in compile_generalized_call_body.
result = f(*[1, 2], *[3], x=5)
assert result == ((1, 2, 3), {'x': 5})

result = funcs[0](*[1, 2], *[3], x=5)
assert result == ((1, 2, 3), {'x': 5})

# === Keywords after a **unpack keep call-site order ===
# Keywords after a ** unpack keep source order in kwargs and are evaluated in that order.
assert list(f(**{'a': 1}, b=2)[1]) == ['a', 'b']
assert list(f(x=0, **{'a': 1}, b=2, c=3)[1]) == ['x', 'a', 'b', 'c']
assert list(f(*[1], **{'a': 1}, b=2)[1]) == ['a', 'b']
assert list(funcs[0](**{'a': 1}, b=2)[1]) == ['a', 'b']
assert list(dict(**{'a': 1}, b=2)) == ['a', 'b']


class KwargsTarget:
    def method(self, **kwargs):
        return list(kwargs)


assert KwargsTarget().method(**{'a': 1}, b=2) == ['a', 'b']

order = []


def record(tag, value):
    order.append(tag)
    return value


f(**record('unpack', {'a': 1}), b=record('b', 2))
assert order == ['unpack', 'b']

order.clear()
try:
    dict(**record('unpack', {'a': 1}), a=record('a', 2))
    assert False, 'dict with a keyword repeating a **kwargs key should raise TypeError'
except TypeError as e:
    assert e.args == ("dict() got multiple values for keyword argument 'a'",)
assert order == ['unpack', 'a']

# A run of keywords after a ** unpack still raises on a key the unpack already gave.
try:
    f(**{'b': 1}, a=2, b=3)
    assert False, 'repeating a **kwargs key in a later keyword should raise TypeError'
except TypeError as e:
    assert e.args[0].endswith("f() got multiple values for keyword argument 'b'")

try:
    f(a=1, b=2, **{'b': 3}, c=4)
    assert False, 'a **kwargs key repeating an earlier keyword should raise TypeError'
except TypeError as e:
    assert e.args[0].endswith("f() got multiple values for keyword argument 'b'")

try:
    KwargsTarget().method(**{'b': 1}, a=2, b=3)
    assert False, 'repeating a **kwargs key in a later method keyword should raise TypeError'
except TypeError as e:
    assert e.args[0].endswith("method() got multiple values for keyword argument 'b'")

assert KwargsTarget().method(x=0, **{'a': 1}, b=2, c=3) == ['x', 'a', 'b', 'c']

order.clear()
f(x=record('x', 0), **record('unpack', {'a': 1}), b=record('b', 2), c=record('c', 3))
assert order == ['x', 'unpack', 'b', 'c']
