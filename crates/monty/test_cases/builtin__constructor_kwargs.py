# constructors and methods with one optional positional argument reject keywords by name
def error(func, *args, **kwargs):
    try:
        func(*args, **kwargs)
    except TypeError as exc:
        return str(exc)
    raise AssertionError('expected TypeError')


for func, name in (
    (list, 'list'),
    (tuple, 'tuple'),
    (set, 'set'),
    (frozenset, 'frozenset'),
    (float, 'float'),
    (bool, 'bool'),
    ([1].pop, 'list.pop'),
):
    message = name + '() takes no keyword arguments'
    assert error(func, a=1) == message, name
    assert error(func, 1, a=1) == message, name
    assert error(func, 1, 2, a=1) == message, name

assert error(list, 1, 2) == 'list expected at most 1 argument, got 2'

# Counter.most_common is a Python function, so `n` can be passed by keyword
from collections import Counter

c = Counter('aab')
assert c.most_common(n=1) == [('a', 2)]
assert Counter.most_common(c, n=None) == [('a', 2), ('b', 1)]
assert error(c.most_common, x=1) == "Counter.most_common() got an unexpected keyword argument 'x'"
assert error(c.most_common, 1, n=1) == "Counter.most_common() got multiple values for argument 'n'"
assert error(c.most_common, 1, 2) == 'Counter.most_common() takes from 1 to 2 positional arguments but 3 were given'
