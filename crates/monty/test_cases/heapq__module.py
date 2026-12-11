# heapq is vendored from CPython's own source; see crates/monty/stdlib/
import heapq
import heapq as again
from heapq import heapify, heappop, heappush, heappushpop, heapreplace, merge, nlargest, nsmallest

# === Module identity ===
assert heapq is again
assert heapq.__name__ == 'heapq'
assert heapq.__all__ == [
    'heappush',
    'heappop',
    'heapify',
    'heapreplace',
    'heappushpop',
    'heappush_max',
    'heappop_max',
    'heapify_max',
    'heapreplace_max',
    'heappushpop_max',
    'nlargest',
    'nsmallest',
    'merge',
]

# === Min-heap ===
h = []
for x in [5, 1, 8, 3, 9, 2, 7]:
    heappush(h, x)
assert h[0] == 1
assert [heappop(h) for _ in range(len(h))] == [1, 2, 3, 5, 7, 8, 9]
assert h == []

data = [9, 4, 7, 1, 8, 2, 6, 3, 5, 0]
heapify(data)
assert data == [0, 1, 2, 3, 4, 7, 6, 9, 5, 8]
assert heapreplace(data, 10) == 0
assert data[0] == 1
assert heappushpop(data, -1) == -1
assert heappushpop(data, 3) == 1
assert sorted(data) == [2, 3, 3, 4, 5, 6, 7, 8, 9, 10]

# tuples order by priority, then by payload
tasks = []
heappush(tasks, (2, 'write'))
heappush(tasks, (1, 'plan'))
heappush(tasks, (3, 'ship'))
assert [heappop(tasks)[1] for _ in range(3)] == ['plan', 'write', 'ship']

# === Max-heap (new in 3.14) ===
m = [3, 1, 4, 1, 5, 9, 2, 6]
heapq.heapify_max(m)
assert m[0] == 9
heapq.heappush_max(m, 7)
assert heapq.heappop_max(m) == 9
assert heapq.heapreplace_max(m, 0) == 7
assert heapq.heappushpop_max(m, 8) == 8
assert [heapq.heappop_max(m) for _ in range(len(m))] == [6, 5, 4, 3, 2, 1, 1, 0]

# === merge ===
assert list(merge([1, 4, 7], [2, 5, 8], [3, 6, 9])) == [1, 2, 3, 4, 5, 6, 7, 8, 9]
assert list(merge([], [1], [])) == [1]
assert list(merge(['a', 'cc'], ['bbb'], key=len)) == ['a', 'cc', 'bbb']
assert list(merge([9, 5, 1], [8, 2], reverse=True)) == [9, 8, 5, 2, 1]
assert list(merge([1, 2, 3], [])) == [1, 2, 3]
assert list(merge(['x', 'yyy'], key=len)) == ['x', 'yyy']
assert list(merge()) == []


class OverriddenNext:
    def __init__(self):
        self.items = iter([1, 3])
        self.__next__ = self.advance

    def __iter__(self):
        return self

    def __next__(self):
        raise AssertionError('merge used the class method')

    def advance(self):
        return next(self.items)


assert list(merge(OverriddenNext(), [2, 4])) == [1, 2, 3, 4]

# CPython delegates the last iterator to yield from, which uses its class's __next__.
for key in (None, lambda value: value):
    tail = merge(OverriddenNext(), key=key)
    assert next(tail) == 1
    try:
        next(tail)
    except AssertionError as exc:
        assert str(exc) == 'merge used the class method'
    else:
        assert False, 'merge did not delegate to the last iterator'

# merge is lazy and reads each input only as far as it needs
lazy = merge(iter([1, 3, 5]), iter([2, 4]))
assert next(lazy) == 1
assert next(lazy) == 2
assert list(lazy) == [3, 4, 5]

# === nlargest / nsmallest ===
nums = [1, 8, 2, 23, 7, -4, 18, 23, 42, 37, 2]
assert nlargest(3, nums) == [42, 37, 23]
assert nsmallest(3, nums) == [-4, 1, 2]
assert nlargest(1, nums) == [42]
assert nsmallest(0, nums) == []
assert nlargest(20, nums) == sorted(nums, reverse=True)
words = ['pear', 'fig', 'banana', 'kiwi']
assert nsmallest(2, words, key=len) == ['fig', 'pear']
assert nlargest(2, words, key=len) == ['banana', 'pear']
assert nsmallest(2, iter([5, 3, 9])) == [3, 5]
# n == 1 uses min()/max() with a sentinel default
assert nlargest(1, []) == []
assert nsmallest(1, [], key=abs) == []
assert nsmallest(1, [3, -1, 2], key=abs) == [-1]

# === Errors ===
# the message differs: CPython's C accelerator says 'index out of range', the Python source 'pop from empty list'
try:
    heappop([])
    assert False, 'expected IndexError'
except IndexError:
    pass
