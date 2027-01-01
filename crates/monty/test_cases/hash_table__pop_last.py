# `dict.popitem` and `set.pop` interleaved with other changes to the same container.

# === popitem skips deleted items at the end ===
d = {i: str(i) for i in range(100)}
for i in range(90, 100, 2):
    del d[i]
del d[99]
assert d.popitem() == (97, '97')
d[98] = 'again'
d[1] = 'updated'
assert list(d)[-3:] == [93, 95, 98]
assert d.popitem() == (98, 'again')
assert [d.popitem()[0] for _ in range(len(d))] == [95, 93, 91] + list(range(89, -1, -1))
assert d == {}
d['x'] = 1
assert list(d.items()) == [('x', 1)]

# === Popping and adding during iteration keeps the size, so the loop goes on ===
d = {1: 1, 2: 2, 3: 3}
seen = []
for key in d:
    seen.append(key)
    if len(seen) == 3:
        d.popitem()
        d[4] = 4
assert seen == [1, 2, 3]
assert list(d) == [1, 2, 4]

# === An iterator past the new end stops with the usual error ===
d = {1: 1, 2: 2, 3: 3}
it = iter(d)
assert [next(it), next(it), next(it)] == [1, 2, 3]
d.popitem()
d.popitem()
try:
    next(it)
    assert False, 'expected RuntimeError'
except RuntimeError as exc:
    assert str(exc) == 'dictionary changed size during iteration'

# === set.pop empties a set that can then be refilled ===
s = set(range(100))
s.discard(99)
assert sorted(s.pop() for _ in range(99)) == list(range(99))
assert s == set()
s.add(5)
assert s == {5}
