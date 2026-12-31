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
