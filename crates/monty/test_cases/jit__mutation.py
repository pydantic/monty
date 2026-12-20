# Loops hot enough for the `jit` feature to compile, appending to lists and reading and writing dicts.
# Without the feature these run in the interpreter and must give the same results.
from collections import defaultdict

# === List append ===
a = []
for i in range(100_000):
    a.append(i)
assert sum(a) == 4_999_950_000

# === Appending floats, bools, None and strings through two names ===
b = []
c = b
words = 'abc'
for i in range(5000):
    b.append(i * 0.5)
    c.append(i % 2 == 0)
    b.append(None)
    b.append(words)
    b.append(words[i % 3])
assert len(b) == 25000
assert b[:5] == [0.0, True, None, 'abc', 'a']
assert b[3] is words
assert b[-1] == 'b'

# === A list that grows while it is iterated ===
g = [1, 2, 3]
n = 0
for x in g:
    n += x
    if len(g) < 3000:
        g.append(x + 1)
assert len(g) == 3000
assert n == sum(g)


# === Appending in a function ===
def fill(n):
    out = []
    for i in range(n):
        out.append(i * i)
    return out


assert sum(fill(5000)) == sum(i * i for i in range(5000))

# === String keys: lookups, membership and get ===
d = {'a': 1, 'b': 2, 'c': 3}
keys = ['a', 'b', 'c', 'zz']
t = 0
for i in range(4000):
    k = keys[i % 4]
    if k in d:
        t += d[k]
    t += d.get(k, 10)
    if k not in d:
        t += 100
assert t == 1000 * (1 + 2 + 3) * 2 + 1000 * 110

# === Counting into a dict that starts empty ===
counts = {}
for i in range(5000):
    k = keys[i % 4]
    counts[k] = counts.get(k, 0) + 1
assert counts == {'a': 1250, 'b': 1250, 'c': 1250, 'zz': 1250}

# === Storing with int keys ===
sq = {}
for i in range(5000):
    sq[i] = i * i
    sq[i % 7] = -1
assert len(sq) == 5000
assert sq[6] == -1
assert sq[4999] == 4999 * 4999

# === String values, and get without a default ===
names = {1: 'one', 2: 'two', 3: 'three'}
ln = 0
for i in range(4000):
    ln += len(names[i % 3 + 1])
    v = names.get(i % 5)
    if v is not None:
        ln += 1
assert ln == 1333 * 3 + 1334 * 3 + 1333 * 5 + 2400

# === A get that may be None ===
maybe = {'x': 5}
u = 0
for i in range(4000):
    v = maybe.get(keys[i % 4] if i % 2 else 'x')
    if v is None:
        u += 1
    else:
        u += v
assert u == 2000 * 5 + 2000

# === String keys and values built in the loop ===
tags = {}
words = ['red', 'green', 'blue']
for i in range(3000):
    tags[words[i % 3] + '-' + 'ab'[i % 2]] = words[(i + 1) % 3]
assert len(tags) == 6
assert tags['red-a'] == 'green'

# === A missing key raises ===
try:
    for i in range(3000):
        t += d['a' if i < 2999 else 'nope']
    assert False, 'expected KeyError'
except KeyError as e:
    assert e.args == ('nope',)

# === A defaultdict fills in missing keys ===
dd = defaultdict(int)
for i in range(3000):
    dd[keys[i % 4]] += 1
assert dd['a'] == 750

# === A dict value replaced while its old string is still in use ===
held = {'k': 'v' * 40, 'n': 'x'}
acc = 0
for i in range(3000):
    old = held['k']
    held['k'] = old[:1] + 'w' * 39 if i % 2 else 'v' * 40
    acc += len(old) + ord(old[1])
assert acc == 475499

# === Strings stored in a dict keep their identity ===
long_key = 'k' * 60
long_keys = [long_key, 'q' * 60]
stored = {}
for i in range(3000):
    key = long_keys[i % 2]
    stored[key] = key
assert stored[long_key] is long_key
assert list(stored)[0] is long_key
