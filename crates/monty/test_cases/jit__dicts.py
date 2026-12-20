# Loops and functions hot enough for the `jit` feature to compile, reading dicts with int keys.
# Without the feature these run in the interpreter and must give the same results.
from collections import defaultdict

# === Lookups and membership ===
squares = {i: i * i for i in range(64)}
total = 0
hits = 0
misses = 0
for i in range(2000):
    k = i % 80
    if k in squares:
        total += squares[k]
        hits += 1
    if k not in squares:
        misses += 1
assert total == 2133600
assert hits == 1600
assert misses == 400
assert len(squares) == 64

size = 0
for i in range(300):
    size += len(squares)
assert size == 19200

# === Negative keys, and -1 whose hash is adjusted ===
signed = {-3: 30, -2: 20, -1: 10, 0: 5, 1: 1}
acc = 0
for i in range(1000):
    acc += signed[i % 5 - 3]
assert acc == 13200

# === Float and bool values ===
halves = {i: i / 2 for i in range(32)}
fsum = 0.0
for i in range(640):
    fsum += halves[i % 32]
assert fsum == 4960.0

flags = {i: i % 3 == 0 for i in range(30)}
on = 0
for i in range(600):
    if flags[i % 30]:
        on += 1
assert on == 200

# === Mixed value types: other types run in the interpreter ===
mixed = {0: 1, 1: 2.5, 2: 'three', 3: None, 4: 4}
ints = 0
for i in range(500):
    value = mixed[i % 5]
    if value is None:
        ints += 100
    elif i % 5 in (0, 4):
        ints += value
assert ints == 10500

# === Keys that are equal to ints but are not ints ===
odd_keys = {True: 7, 2.0: 9, 3: 11}
by_int = 0
for i in range(600):
    by_int += odd_keys[i % 3 + 1]
assert by_int == 5400

found = 0
for i in range(600):
    if i % 4 in odd_keys:
        found += 1
assert found == 450

# === A dict in a function, read through a global ===
table = {i: i + 1 for i in range(100)}


def walk(n):
    position = 0
    steps = 0
    for _ in range(n):
        position = table[position % 100]
        steps += position
    return steps


assert walk(1000) == 50500
assert walk(50) == 1275


def lookup(k):
    return table[k] if k in table else -1


chained = 0
for i in range(1500):
    chained += lookup(i % 120)
assert chained == 62190

# === A dict that changes between loops ===
growing = {0: 0}
for step in range(5):
    growing[step + 1] = step * 10
    partial = 0
    for i in range(300):
        if i % 8 in growing:
            partial += growing[i % 8]
    assert partial >= 0
assert partial == 3730

# === Missing keys ===
try:
    for i in range(200):
        squares[i]
    assert False, 'expected KeyError'
except KeyError:
    pass
assert i == 64

counts = defaultdict(int)
counts[1] = 5
seen = 0
for i in range(300):
    seen += counts[i % 3]
assert seen == 500
assert sorted(counts) == [0, 1, 2]

# === A variable that stops being a dict ===
source = {i: i for i in range(10)}
switched = 0
for i in range(400):
    if i == 200:
        source = [i * 2 for i in range(10)]
    switched += source[i % 10]
assert switched == 2700
