# Loops hot enough for the `jit` feature to compile, working on values native code cannot hold
# unboxed: it calls the VM for those instructions and keeps the ints, floats and strings unboxed.
# Without the feature these run in the interpreter and must give the same results.

# === Unpacking rows and building strings ===
def summarise(rows):
    total = 0
    names = []
    for row in rows:
        a, b = row
        total += a * 2 + b
        names.append(str(a) + ':' + f'{b:03d}')
    return total, names


rows = [(i, i * 3) for i in range(3000)]
total, names = summarise(rows)
assert total == 22_492_500
assert names[:2] == ['0:000', '1:003']
assert names[-1] == '2999:8997'

# === Dict items, nested unpacking and a dict store ===
d = {'k' + str(i): [i, str(i)] for i in range(3000)}
acc = 0
out = {}
for k, v in d.items():
    num, text = v
    if num % 3 == 0:
        acc += num
    out[text] = len(k) + num
assert acc == 1_498_500
assert out['2999'] == 5 + 2999
assert len(out) == 3000

# === enumerate and zip ===
res = []
for i, x in enumerate(['a', 'bb', 'ccc'] * 1000):
    res.append((i, x.upper()))
assert res[4] == (4, 'BB')
assert len(res) == 3000
pairs = {}
for a, b in zip(range(3000), 'abcdefghij' * 300):
    pairs[b] = pairs.get(b, 0) + a
assert pairs['a'] == sum(range(0, 3000, 10))
assert pairs['j'] == sum(range(9, 3000, 10))


# === An exception raised by an instruction the VM ran, caught inside the loop ===
def caught_inside(items):
    good = 0
    bad = []
    for i, item in enumerate(items):
        try:
            good += 10 // item
        except ZeroDivisionError:
            bad.append(i)
        except TypeError as exc:
            bad.append(str(exc))
    return good, bad


good, bad = caught_inside([1, 2, 0, 5, 'x', 10] * 500)
assert good == 500 * 18
assert bad[:4] == [
    2,
    "unsupported operand type(s) for //: 'int' and 'str'",
    8,
    "unsupported operand type(s) for //: 'int' and 'str'",
]
assert len(bad) == 1000


# === An exception that leaves the loop ===
def lookup_all(table, keys):
    total = 0
    for k in keys:
        total += table[k]
    return total


table = {'a': 1, 'b': 2}
assert lookup_all(table, ['a', 'b'] * 1500) == 4500
try:
    lookup_all(table, ['a'] * 2500 + ['zz'])
    assert False, 'expected KeyError'
except KeyError as exc:
    assert exc.args == ('zz',)


# === Calls that push a frame ===
def double(x):
    return [x, x]


def calls(n):
    out = []
    acc = 0
    for i in range(n):
        pair = double(i)
        acc += pair[0] + len(pair)
        out.append(pair)
    return acc, out[-1]


assert calls(3000) == (sum(range(3000)) + 6000, [2999, 2999])

# === A callee rebinding globals the loop holds ===
counter = 0
label = 'a'
items = [1, 2, 3]


def bump(i):
    global counter, label, items
    if i % 1000 == 999:
        counter += 1000
        label = label + 'b'
        items = items + [i]
    return [i]


for i in range(3000):
    counter += 1
    seen = label
    got = bump(i)
    counter += len(items) - 3 + got[0] - i
    assert label.startswith(seen)
assert counter == 3000 + 3000 + 1000 + 2000 + 3
assert label == 'abbb'
assert items == [1, 2, 3, 999, 1999, 2999]

# === The left operand is read before a call rebinds its global ===
g = [0]


def swap():
    global g
    g = [100]
    return [1]


res = []
for i in range(3000):
    g = [i]
    res.append(g + swap())
assert res[2999] == [2999, 1]
assert g == [100]


# === Generators ===
def gen(n):
    for i in range(n):
        yield (i, str(i))


total = 0
texts = []
for num, text in gen(3000):
    total += num
    if num % 1000 == 0:
        texts.append(text)
assert total == sum(range(3000))
assert texts == ['0', '1000', '2000']

# === break, continue and else with objects ===
found = None
for row in [[1, 2], [3, 4]] * 1500 + [[5, 6]]:
    for cell in row:
        if cell == 6:
            found = row
            break
    else:
        continue
    break
assert found == [5, 6]

grid = [[i * j for j in range(8)] for i in range(400)]
tot = 0
for row in grid:
    for cell in row:
        if cell % 2:
            continue
        tot += cell
assert tot == sum(c for r in grid for c in r if c % 2 == 0)

# === Truth of objects, `and` and `or` keeping a value ===
values = ['', 'x', None, 'yy', [], [0]] * 500
kept = []
count = 0
for value in values:
    first = value or 'default'
    second = value and 'set'
    if value:
        count += 1
    if not value:
        kept.append(first)
    kept.append(second)
assert count == 1500
assert kept[:9] == ['default', '', 'set', 'default', None, 'set', 'default', [], 'set']
assert len(kept) == 4500


# === Objects with dunder methods ===
class Vec:
    def __init__(self, x):
        self.x = x

    def __add__(self, other):
        return Vec(self.x + other.x)

    def __bool__(self):
        return self.x % 2 == 0

    def __eq__(self, other):
        return self.x == other.x


vec = Vec(0)
evens = 0
for i in range(3000):
    v = Vec(i)
    vec = vec + v
    if v:
        evens += 1
    if v == Vec(7):
        evens += 10_000
assert vec.x == sum(range(3000))
assert evens == 1500 + 10_000

# === Comprehensions ===
words = ['alpha', 'beta', 'gamma', 'delta'] * 1000
lens = [len(w) for w in words]
assert sum(lens) == 1000 * 19
by_len = {w: len(w) + i for i, w in enumerate(words)}
assert by_len['delta'] == 5 + 3999
upper = {w.upper() for w in words if 'a' in w}
assert upper == {'ALPHA', 'BETA', 'GAMMA', 'DELTA'}
nested = [(i, j) for i in range(100) for j in range(i) if (i + j) % 7 == 0]
assert len(nested) == 707
squares = [x * x for x in range(5000) if x % 2]
assert sum(squares) == 20_833_332_500

# === String building ===
parts = []
for i in range(3000):
    parts.append(f'{i}-{i * 2:04d}' + str(i % 3) + repr(i))
assert parts[7] == '7-001417'
assert ','.join(parts).count(',') == 2999
shout = ''
for ch in 'héllo wörld' * 300:
    shout += ch.upper()
assert shout == 'HÉLLO WÖRLD' * 300

# === Variables that change type ===
x = 0
for i in range(3000):
    if i == 2000:
        x = 'now a string'
    elif i < 2000:
        x += i
    else:
        x += '!'
assert x == 'now a string' + '!' * 999
best = None
for row in [(3, 'c'), (9, 'z'), (5, 'e')] * 1000:
    if best is None or row[0] > best[0]:
        best = row
assert best == (9, 'z')
