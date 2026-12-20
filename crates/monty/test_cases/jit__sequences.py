# Cases for the experimental native compiler's reads of lists and tuples.
# They run in every build; `MONTY_JIT_THRESHOLD=2` with the `jit` feature compiles them.
def total(xs):
    t = 0
    for x in xs:
        t += x
    return t


def dot(xs, ys):
    t = 0.0
    for i in range(len(xs)):
        t += xs[i] * ys[i]
    return t


def last(xs, n):
    t = 0
    i = 0
    while i < n:
        t += xs[-1 - i % len(xs)] + xs[i % len(xs)]
        i += 1
    return t


def oob(xs):
    t = 0
    for i in range(10):
        t += xs[i]
    return t


def grow(xs):
    t = 0
    for x in xs:
        t += x
        if x == 3 and len(xs) < 12:
            xs.append(100)
    return t


TABLE = (3, 1, 4, 1, 5, 9, 2, 6)


def use_table(n):
    t = 0
    for i in range(n):
        t = t * 3 + TABLE[i % 8]
        t %= 1000003
    return t


def lookup(i):
    return TABLE[i] * 2


def call_lookup(n):
    t = 0
    for i in range(n):
        t += lookup(i % 8)
    return t


def shadow(xs, n):
    t = 0
    for i in range(n):
        t += len(xs) + len('ab')
    return t


ints = list(range(1000))
floats = [i * 0.5 for i in range(1000)]

# === for over lists and tuples ===
assert total(ints) == 499500
assert total(floats) == 249750.0
assert total(tuple(ints)) == 499500
assert total([]) == 0
assert total([True, False, True]) == 2
assert total([2**62, 2**62, 5]) == 9223372036854775813
assert total([1, 2**70, 3]) == 1180591620717411303428

# === items native code cannot hold ===
try:
    total([1, 2.5, 3, None, 'x', 4])
    assert False, 'expected TypeError'
except TypeError as exc:
    assert str(exc) == "unsupported operand type(s) for +=: 'float' and 'NoneType'"

# === subscripts and len ===
assert dot(ints, floats) == 166416750.0
assert dot(floats, floats) == 83208375.0
assert last(ints, 5000) == 4995000
assert last((1.5, 2.5), 100) == 400.0
try:
    oob([1, 2, 3])
    assert False, 'expected IndexError'
except IndexError as exc:
    assert str(exc) == 'list index out of range'

# === a list that grows while it is iterated ===
assert grow([1, 2, 3, 4]) == 110
assert grow([3, 3, 3]) == 309

# === global sequences, read from loops and from called functions ===
assert use_table(1000) == 453130
assert call_lookup(1000) == 7750
TABLE = [1.5] * 8
assert use_table(1000) == 304912.0
assert call_lookup(1000) == 3000.0

# === nested for over tuples at module level ===
m = 0
for row in ((1, 2), (3, 4), (5, 6)):
    for v in row:
        m += v
assert m == 21

# === len of other objects, and a rebound len ===
assert shadow(ints, 50) == 50100
assert shadow((1, 2), 50) == 200
len = lambda x: 7
assert shadow(ints, 50) == 700
assert last(ints, 50) == 49950
