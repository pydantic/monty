import _collections
import collections
from collections import Counter, defaultdict, deque, namedtuple

# === the native `_collections` and pure-Python `collections` split ===
# `collections` re-exports `_collections`'s native types.
for name in ('defaultdict', 'deque'):
    assert getattr(collections, name) is getattr(_collections, name)
assert collections.__name__ == 'collections'
assert not hasattr(_collections, '__all__')
assert {'Counter', 'UserDict', 'UserList', 'UserString', 'defaultdict', 'deque', 'namedtuple'} <= set(collections.__all__)
assert all(hasattr(collections, name) for name in collections.__all__)

# Sanity checks on the re-exported names.
assert deque([1, 2, 3]) == _collections.deque([1, 2, 3])
assert Counter('aab')['a'] == 2
assert defaultdict(list)['missing'] == []
Point = namedtuple('Point', 'x y')
assert Point(1, 2) == (1, 2)
