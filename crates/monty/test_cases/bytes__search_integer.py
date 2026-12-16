# Adapted from CPython 3.14 Lib/test/test_bytes.py, BaseBytesTest search methods.
# https://github.com/python/cpython/blob/3.14/Lib/test/test_bytes.py


class Index:
    def __init__(self, value):
        self.value = value

    def __index__(self):
        return self.value


class IntOnly:
    def __int__(self):
        return 105


class RaisingIndex:
    def __index__(self):
        raise ZeroDivisionError('index failed')


data = b'mississippi'
for method, expected, bounded in [
    ('find', 1, 7),
    ('rfind', 10, 7),
    ('count', 4, 1),
    ('index', 1, 7),
    ('rindex', 10, 7),
]:
    search = getattr(data, method)
    try:
        search()
    except TypeError as exc:
        assert str(exc) == f'{method} expected at least 1 argument, got 0'
    else:
        assert False
    try:
        search(105, start=0)
    except TypeError as exc:
        assert str(exc) == f'bytes.{method}() takes no keyword arguments'
    else:
        assert False
    for needle in [105, Index(105), b'i', bytes([105])]:
        assert search(needle) == expected
        assert search(needle, -5, -1) == bounded
    for absent in [119, Index(119)]:
        try:
            result = search(absent)
        except ValueError:
            assert method in ['index', 'rindex']
        else:
            assert method not in ['index', 'rindex']
            assert result == (0 if method == 'count' else -1)
    for value in [-1, 256, 2**100, -(2**100)]:
        for needle in [value, Index(value)]:
            try:
                search(needle, 100, 0)
            except ValueError as exc:
                assert str(exc) == 'byte must be in range(0, 256)'
            else:
                assert False, (method, needle)
    for needle in [1.5, 'i', None, IntOnly()]:
        try:
            search(needle)
        except TypeError as exc:
            assert str(exc) == f"argument should be integer or bytes-like object, not '{type(needle).__name__}'"
        else:
            assert False, (method, needle)
    try:
        search(Index('i'))
    except TypeError as exc:
        assert str(exc) == 'Index.__index__() must return an int, not str'
    else:
        assert False
    try:
        search(RaisingIndex())
    except ZeroDivisionError as exc:
        assert str(exc) == 'index failed'
    else:
        assert False

data = b'\x00\x01\xff\x01'
assert data.find(False) == 0
assert data.rfind(True) == 3
assert data.count(True) == 2
assert data.index(255) == 2
assert data.rindex(Index(255)) == 2
