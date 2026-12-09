d = {}
items = []

for method, name in (
    (d.get, 'dict.get'),
    (d.pop, 'dict.pop'),
    (d.setdefault, 'dict.setdefault'),
    (items.insert, 'list.insert'),
    (items.pop, 'list.pop'),
):
    try:
        method(1, 2, 3, unexpected=[])
    except TypeError as exc:
        assert str(exc) == f'{name}() takes no keyword arguments'
    else:
        raise AssertionError(f'{name} accepted a keyword argument')
