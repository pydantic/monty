# Adapted from CPython's BaseBytesTest.test_none_arguments and prefix/suffix tests.
# https://github.com/python/cpython/blob/3.14/Lib/test/test_bytes.py
from collections import namedtuple

data = b'abcabc'
assert data.startswith(b'ab')
assert data.endswith(b'bc')
assert not data.startswith(b'bc')
assert not data.endswith(b'ab')
assert data.startswith((b'x', b'bc'), 1, 3)
assert data.endswith((b'x', b'ab'), -6, -4)
assert data.startswith(bytes(), None, None)
assert data.endswith(bytes(), 6)
assert not data.startswith(bytes(), 7)
assert not data.endswith(bytes(), 2, 1)
assert not data.startswith(())
assert not data.endswith(())
# A matching entry prevents inspection of later invalid tuple entries.
assert data.startswith((b'a', None))
assert data.endswith((b'c', 42))
Pair = namedtuple('Pair', ['first', 'second'])
assert data.startswith(Pair(b'x', b'ab'))
assert data.endswith(Pair(b'x', b'bc'))
assert data.startswith(Pair(b'a', None))
assert data.endswith(Pair(b'c', None))
for method in [data.startswith, data.endswith]:
    for candidates in [(b'x', 97), Pair(b'x', 97)]:
        try:
            method(candidates)
        except TypeError as exc:
            assert str(exc) == "a bytes-like object is required, not 'int'"
        else:
            assert False
for candidate in [None, 97, 'a', [b'abc'], (None, b'a'), (b'x', (b'a',))]:
    for end in [0, 6]:
        try:
            data.startswith(candidate, 0, end)
        except TypeError:
            pass
        else:
            assert False
        try:
            data.endswith(candidate, 0, end)
        except TypeError:
            pass
        else:
            assert False
