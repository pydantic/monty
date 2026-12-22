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


table = (3, 1, 4, 1, 5, 9, 2, 6)


def use_table(n):
    t = 0
    for i in range(n):
        t = t * 3 + table[i % 8]
        t %= 1000003
    return t


def lookup(i):
    return table[i] * 2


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
table = [1.5] * 8
assert use_table(1000) == 304912.0
assert call_lookup(1000) == 3000.0

# === nested for over tuples at module level ===
m = 0
for row in ((1, 2), (3, 4), (5, 6)):
    for v in row:
        m += v
assert m == 21


# === Appends written in place ===
def append_kinds(n):
    out = []
    for i in range(n):
        out.append(i * 0.5)
        if i % 7 == 0:
            out.append(i)
        if i % 11 == 0:
            out.append(None)
        if i % 13 == 0:
            out.append(i % 2 == 0)
    return len(out), out[:6], out[-4:], sum(x for x in out if isinstance(x, float))


assert append_kinds(3000) == (3933, [0.0, 0, None, True, 0.5, 1.0], [2996, 1498.5, 1499.0, 1499.5], 2249250.0)


def append_aliased(n):
    a = []
    b = a
    for i in range(n):
        a.append(i)
        b.append(-i)
    return len(a), a[-4:], a is b


assert append_aliased(3000) == (6000, [2998, -2998, 2999, -2999], True)


def append_read_back(n):
    out = [0]
    total = 0
    for i in range(n):
        out.append(out[-1] + i)
        total += out[len(out) - 1] + len(out)
    return total, out[-1], len(out)


assert append_read_back(3000) == (4504504000, 4498500, 3001)


def grow_while_iterating(n):
    xs = [1, 2, 3]
    steps = 0
    for x in xs:
        if len(xs) < n:
            xs.append(x + 1)
        steps += 1
    return steps, len(xs), xs[-3:]


assert grow_while_iterating(3000) == (3000, 3000, [1000, 1001, 1002])


def append_mixed(n):
    out = []
    for i in range(n):
        out.append(i)
        if i == n - 5:
            out.append('text')
            out.append([i])
        out[i] = out[i] * 2
    return len(out), out[-8:]


assert append_mixed(3000) == (3002, [5988, 5990, 'texttext', [2995, 2995], 5992, 5994, 2998, 2999])


def append_raises(n):
    out = []
    try:
        for i in range(n):
            out.append(i)
            out.append(10 // (n - 1 - i))
    except ZeroDivisionError:
        pass
    return len(out), out[-3:]


assert append_raises(3000) == (5999, [2998, 10, 2999])


def append_nested(n):
    rows = [[] for _ in range(4)]
    flat = rows[1]
    for i in range(n):
        flat.append(i)
        rows[i % 4].append(i * 2)
    return [len(r) for r in rows], rows[1][-4:], flat is rows[1]


assert append_nested(3000) == ([750, 3750, 750, 750], [2997, 5994, 2998, 2999], True)


def append_then_sort(n):
    out = []
    for i in range(n):
        out.append(i)
        if i % 500 == 0:
            s = sum(out)
            out.append(s)
            out.sort()
    return len(out), out[-2:]


assert append_then_sort(3000) == (3006, [2998, 2999])


# === zip and enumerate read in place ===
def zip_short_second(n):
    a = [i * 0.5 for i in range(n)]
    b = [i for i in range(n - 7)]
    ia = iter(a)
    total = 0.0
    for x, y in zip(ia, b):
        total += x * y
    return total, next(ia, 'spent'), next(ia, 'spent')


assert zip_short_second(3000) == (4466334180.0, 1497.0, 1497.5)


def zip_short_first(n):
    a = [i for i in range(n - 7)]
    b = [i * 0.5 for i in range(n)]
    ib = iter(b)
    total = 0.0
    for x, y in zip(a, ib):
        total += x * y
    return total, next(ib, 'spent')


assert zip_short_first(3000) == (4466334180.0, 1496.5)


def zip_grows(n):
    a = [1.0, 2.0, 3.0]
    b = [1, 2, 3]
    steps = 0
    for x, y in zip(a, b):
        if len(a) < n:
            a.append(x + 1.0)
            b.append(y + 1)
        steps += 1
    return steps, a[-1], b[-1]


assert zip_grows(3000) == (3000, 1002.0, 1002)


def zip_advanced_inside(n):
    a = list(range(n))
    z = zip(a, a)
    total = 0
    skipped = 0
    for x, y in z:
        total += x + y
        if x % 100 == 0:
            skipped += next(z, (0, 0))[0]
    return total, skipped


assert zip_advanced_inside(3000) == (8909940, 43530)


def enumerate_counts(n):
    a = [i * 1.5 for i in range(n)]
    total = 0.0
    last = -1
    for i, x in enumerate(a, 10):
        total += i * x
        last = i
    e = enumerate(a, 2**63 - 3)
    seen = []
    for i, x in e:
        seen.append(i)
        if len(seen) == 6:
            break
    return total, last, seen


assert enumerate_counts(3000) == (
    13560728250.0,
    3009,
    [
        9223372036854775805,
        9223372036854775806,
        9223372036854775807,
        9223372036854775808,
        9223372036854775809,
        9223372036854775810,
    ],
)


def zip_same_list(n):
    a = list(range(n))
    return sum(x * y for x, y in zip(a, a)), sum(i - x for i, x in enumerate(a))


assert zip_same_list(3000) == (8995500500, 0)


def zip_tuple_and_type_change(n):
    a = tuple(range(n))
    b = [float(i) for i in range(n)]
    b[n - 3] = 'text'
    out = 0.0
    kinds = []
    for x, y in zip(a, b):
        if isinstance(y, str):
            kinds.append(x)
        else:
            out += x * y
    return out, kinds


assert zip_tuple_and_type_change(3000) == (8986518491.0, [2997])


def zip_break(n):
    a = list(range(n))
    z = zip(a, a)
    for x, y in z:
        if x == n - 10:
            break
    return next(z), len(list(z))


assert zip_break(3000) == ((2991, 2991), 8)


def zip_shrinks(n):
    a = list(range(n))
    b = list(range(n))
    count = 0
    for x, y in zip(a, b):
        count += 1
        if x == n // 2:
            del b[n // 2 + 5 :]
    return count


assert zip_shrinks(3000) == 1505


# === Comprehensions ===
def comprehensions(n):
    a = [((i * 7919) % 10_007) / 100.0 for i in range(n)]
    b = [x * 2 for x in a]
    c = [3.0 * x + 2.0 + ((i * 17) % 11 - 5) / 10.0 for i, x in enumerate(a)]
    d = [x for x in a if x > 50.0]
    e = [i * j for i in range(60) for j in range(60) if (i + j) % 3]
    f = [x + y for x, y in zip(a, b)]
    g = [str(i) for i in range(n)]
    h = [[i, i + 1] for i in range(n)]
    k = {i: i * 2 for i in range(n)}
    s = {i % 7 for i in range(n)}
    p = [(x, y * 2) for x, y in zip(d, d)]
    q = [x * y + z for x, (y, z) in zip(d, zip(d, d))]
    r = [x + y for x in range(60) for y in [x * 2 for _ in range(60)]]
    return sum(a), sum(b), sum(c), len(d), sum(e), sum(f), g[-1], h[-1], len(k), sorted(s), p[-1], sum(q), r[-3:]


assert comprehensions(5000) == (
    250310.78,
    500621.56,
    760931.74,
    2503,
    2088200,
    750932.34,
    '4999',
    [4999, 5000],
    5000,
    [0, 1, 2, 3, 4, 5, 6],
    (93.96, 187.92),
    14811538.3349,
    [177, 177, 177],
)


def comprehension_raises(n):
    try:
        return [10 // (n - 1 - i) for i in range(n)]
    except ZeroDivisionError as exc:
        return str(exc)


assert comprehension_raises(3000) == 'division by zero'
assert [i**2 for i in range(3000) if i > 2995] == [8976016, 8982009, 8988004, 8994001]
long_ints = [2**62 + i for i in range(3000)]
assert long_ints[0] + long_ints[-1] == 9223372036854778807
module_level = [i * i for i in range(5000)]
assert (sum(module_level), module_level[-1]) == (41654167500, 24990001)


# === len of other objects, and a rebound len ===
assert shadow(ints, 50) == 50100
assert shadow((1, 2), 50) == 200
len = lambda x: 7
assert shadow(ints, 50) == 700
assert last(ints, 50) == 49950
