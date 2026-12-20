# Cases for the experimental native compiler's numeric paths: list stores, lists of lists,
# `**`, builtins on numbers, `math` and `random` calls, and loops over pairs.
# They run in every build; `MONTY_JIT_THRESHOLD=2` with the `jit` feature compiles them.
import math
import random


# === Storing into a list ===
def fill(n):
    flags = [True] * n
    for i in range(0, n, 3):
        flags[i] = False
    for i in range(1, 50):
        flags[-i] = None
    counts = [0] * 7
    for i in range(n):
        counts[i % 7] += 1
    return flags[:5], flags[-3:], counts


assert fill(3000) == ([False, True, True, False, True], [None, None, None], [429, 429, 429, 429, 428, 428, 428])


def store_changes_type(n):
    items = [0] * 10
    total = 0.0
    for i in range(n):
        items[i % 10] = i * 0.5
        total += items[(i + 3) % 10]
    return total, items[3]


assert store_changes_type(3000) == (2238764.0, 1496.5)


def store_out_of_range(items, n):
    done = 0
    try:
        for i in range(n):
            items[i] = i
            done += 1
    except IndexError as exc:
        return done, str(exc)
    return done, None


assert store_out_of_range([0] * 2500, 3000) == (2500, 'list assignment index out of range')


def store_in_tuple(items, n):
    done = 0
    try:
        for i in range(n):
            if i > 2000:
                items[i] = 1
            done += items[i]
    except TypeError as exc:
        return done, str(exc)
    return done, None


assert store_in_tuple((1,) * 3000, 3000) == (2001, "'tuple' object does not support item assignment")


# === Lists of lists ===
def multiply(a, b, size):
    out = [[0.0] * size for _ in range(size)]
    for i in range(size):
        for j in range(size):
            total = 0.0
            for k in range(size):
                total += a[i][k] * b[k][j]
            out[i][j] = total
    return out


SIZE = 16
A = [[(i + j) % 7 + 0.5 for j in range(SIZE)] for i in range(SIZE)]
B = [[(i * j) % 5 + 0.25 for j in range(SIZE)] for i in range(SIZE)]
C = multiply(A, B, SIZE)
assert C[3][5] == 14.25
assert C[-1][-1] == 13.25
assert sum(sum(row) for row in C) == 23532.0


def ragged(rows, n):
    total = 0
    try:
        for i in range(n):
            total += rows[i % 4][i % 5]
    except IndexError as exc:
        return total, str(exc)
    return total, None


assert ragged([[1, 2, 3, 4, 5]] * 4, 3000) == (9000, None)
assert ragged([[1, 2, 3, 4, 5], [1, 2, 3, 4, 5], [1, 2, 3], [1, 2, 3, 4, 5]], 3000) == (40, 'list index out of range')


def rows_of_other_things(rows, n):
    total = 0.0
    for i in range(n):
        total += rows[i % 3][1]
    return total


assert rows_of_other_things([[1, 2], (3, 4.5), {1: 7}], 3000) == 13500.0


def nested_store(grid, n):
    for i in range(n):
        grid[i % 3][i % 4] = i
        grid[-1][-1] = grid[0][0] + 1
    return grid


assert nested_store([[0] * 4 for _ in range(3)], 3000) == [
    [2988, 2997, 2994, 2991],
    [2992, 2989, 2998, 2995],
    [2996, 2993, 2990, 2989],
]


def nested_store_in_tuple(grid, n):
    done = 0
    try:
        for i in range(n):
            grid[i % 2][0] = i
            done += 1
    except TypeError as exc:
        return done, str(exc)
    return done, None


assert nested_store_in_tuple([[0], [0]], 3000) == (3000, None)
assert nested_store_in_tuple([[0], (0,)], 3000) == (1, "'tuple' object does not support item assignment")


# === Power ===
def powers(n):
    total = 0.0
    ints = 0
    for i in range(1, n):
        x = i * 0.001
        total += x**2 + x**0.5 + 2**x + i**-1
        ints += i**2 + (-3) ** (i % 5)
    return total, ints


assert powers(3000) == (22561.67864696584, 8995537099)


def cube(x):
    return x**3 - 2.0 * x


def integrate(n):
    total = 0.0
    for i in range(n):
        total += cube(i * 0.001)
    return total


assert integrate(3000) == 11239.50224999999


def power_errors(base, exp, n):
    last = None
    try:
        for i in range(n):
            last = (base - i) ** exp
    except ZeroDivisionError as exc:
        return str(exc)
    except OverflowError:
        # The message is the platform's text for `ERANGE`.
        return 'overflow'
    return last


assert power_errors(2500.0, -1, 3000) == 'zero to a negative power'
assert power_errors(1e300, 2, 3000) == 'overflow'
assert power_errors(2500, 30, 3000) == 2499**30 * 0 + (2500 - 2999) ** 30
assert power_errors(-8.0, 0.5, 1200) == (-1207.0) ** 0.5


# === Builtins on numbers ===
def conversions(n):
    total = 0
    acc = 0.0
    for i in range(n):
        x = i * 0.37 - 500.0
        total += int(x) + abs(i - 1500) + min(i, 2000) + max(i, 7)
        acc += abs(x) + min(x, 3.0) + max(x, -3.0) + float(i)
    return total, acc


assert conversions(3000) == (10911826, 5504454.640000001)


def int_of_special(values):
    out = []
    for value in values * 400:
        try:
            out.append(int(value))
        except (ValueError, OverflowError) as exc:
            out.append(str(exc))
    return out[:6]


assert int_of_special([1.9, -1.9, 1e30, float('nan'), float('inf'), 2.0**62]) == [
    1,
    -1,
    1000000000000000019884624838656,
    'cannot convert float NaN to integer',
    'cannot convert float infinity to integer',
    4611686018427387904,
]


def min_max_nan(values):
    lows = []
    highs = []
    nan = float('nan')
    for value in values * 400:
        lows.append(min(value, nan) == value)
        highs.append(max(nan, value) != value)
    return lows[:2], highs[:2], min(0.0, -0.0), abs(-0.0)


assert min_max_nan([1.5, -2.5]) == ([True, True], [True, True], 0.0, 0.0)


def abs_overflow(n):
    value = -(2**63) + n
    out = 0
    for i in range(n + 1):
        out = abs(value - i)
    return out


assert abs_overflow(1500) == 2**63


def hundred(value):
    return 100


def shadowed(n):
    global abs
    total = 0
    for i in range(n):
        if i == 2000:
            abs = hundred
        total += abs(-5)
    return total


assert shadowed(3000) == 5 * 2000 + 100 * 1000


# === Module functions ===
def distances(n):
    total = 0.0
    floors = 0
    for i in range(n):
        x = i * 0.01 + 1.0
        total += math.sqrt(x * x + 4.0) + math.log(x) + math.sin(x) + math.atan2(x, 2.0) + math.pow(x, 1.5)
        floors += math.floor(x * 1.7) + math.ceil(-x)
    return total, floors


assert distances(3000) == (274216.9208983209, 33576)


def hypotenuse(x, y):
    return math.sqrt(x * x + y * y)


def through_function(n):
    total = 0.0
    for i in range(n):
        total += hypotenuse(i * 0.5, 3.0)
    return total


assert through_function(3000) == 2249318.2099685944


def domain_error(n):
    try:
        for i in range(n):
            math.sqrt(2500.5 - i)
    except ValueError as exc:
        return str(exc)
    return None


assert domain_error(3000) == 'expected a nonnegative input, got -0.5'


class Fake:
    def sqrt(self, x):
        return -1.0


def rebound(n):
    global math
    total = 0.0
    real = math
    for i in range(n):
        if i == 2000:
            math = Fake()
        total += math.sqrt(4.0)
    math = real
    return total


assert rebound(3000) == 2 * 2000 - 1000
assert math.sqrt(9.0) == 3.0


def estimate(n):
    inside = 0
    for _ in range(n):
        x = random.random()
        y = random.random()
        if x * x + y * y < 1.0:
            inside += 1
    return inside


random.seed(12345)
assert estimate(5000) == 3934
assert random.random() == 0.4553124128624343


# === Loops over pairs ===
def fit(xs, ys):
    sx = 0.0
    sxy = 0.0
    for x, y in zip(xs, ys):
        sx += x
        sxy += x * y
    weighted = 0.0
    for i, x in enumerate(xs):
        weighted += i * x
    return sx, sxy, weighted


XS = [i / 8.0 for i in range(3000)]
YS = [i * 0.25 for i in range(3000)]
assert fit(XS, YS) == (562312.5, 281109390.625, 1124437562.5)


def odd_pairs(pairs):
    total = 0
    seen = []
    try:
        for a, b in pairs:
            total += a
            if b is None:
                seen.append(a)
    except (ValueError, TypeError) as exc:
        return total, seen[:2], str(exc)
    return total, seen[:2], None


PAIRS = [(1, 2.5), [3, 4.5], (5, None), (True, 1)] * 500
assert odd_pairs(PAIRS) == (5000, [5, 5], None)
assert odd_pairs(PAIRS + [(1, 2, 3)]) == (5000, [5, 5], 'too many values to unpack (expected 2, got 3)')
assert odd_pairs(PAIRS + [7]) == (5000, [5, 5], 'cannot unpack non-iterable int object')
assert odd_pairs(PAIRS + [('a', 2)])[2] == "unsupported operand type(s) for +=: 'int' and 'str'"


def kept_pairs(pairs):
    last = None
    for pair in pairs:
        last = pair
    return last is pairs[-1]


assert kept_pairs(PAIRS)


# === Loops over zip and enumerate ===
def lazy_pairs(xs, ys):
    total = 0.0
    for x, y in zip(tuple(xs), ys):
        total += x - y
    count = 0
    for i, x in enumerate(xs, 5):
        count += i
        total += x
    # the shorter source ends the loop, and the longer one has lost an item
    longer = iter(xs)
    for a, b in zip(longer, ys[:1500]):
        total += a * b
    return total, count, next(longer)


assert lazy_pairs(XS, YS) == (35121101.5625, 4513500, 187.625)


def strict_zip(xs, ys):
    total = 0.0
    try:
        for x, y in zip(xs, ys, strict=True):
            total += x + y
    except ValueError as exc:
        return total, str(exc)
    return total, None


assert strict_zip(XS, YS) == (1686937.5, None)
assert strict_zip(XS, YS[:2000]) == (749625.0, 'zip() argument 2 is shorter than argument 1')
assert strict_zip(XS[:2000], YS) == (749625.0, 'zip() argument 2 is longer than argument 1')


def growing(n):
    items = [1.0]
    total = 0.0
    for i, x in enumerate(items):
        if i < n:
            items.append(x + 1.0)
        total += i * x
    return total, len(items)


assert growing(3000) == (9009002000.0, 3001)


def mixed_sources(n):
    ints = list(range(n))
    mixed = [i * 0.5 for i in range(n)]
    mixed[n // 2] = 'x'
    total = 0.0
    try:
        for a, b in zip(ints, mixed):
            total += a + b
    except TypeError as exc:
        return total, str(exc)
    return total, None


assert mixed_sources(3000) == (1686375.0, "unsupported operand type(s) for +: 'int' and 'str'")


def big_count(xs):
    last = 0
    for i, x in enumerate(xs, 2**63 - 2000):
        last = i
    return last


assert big_count(XS) == 2**63 + 999


def three_way(xs, ys):
    total = 0.0
    for x, y, z in zip(xs, ys, xs):
        total += x + y + z
    for i, (x, y) in enumerate(zip(xs, ys)):
        total += i * x * y
    return total


assert three_way(XS, YS) == 632392944562.5


# === Stores over items that are not numbers ===
def overwrite(items, n):
    for i in range(n):
        items[i % len(items)] = i * 0.5
    return items[:3], items[-1]


assert overwrite(['a', 'b', 'c'] * 700, 3000) == ([1050.0, 1050.5, 1051.0], 1049.5)
assert overwrite([None] * 2100, 3000) == ([1050.0, 1050.5, 1051.0], 1049.5)
assert overwrite([[1], (2,), {3: 4}] * 700, 3000) == ([1050.0, 1050.5, 1051.0], 1049.5)


def keeps_shared(n):
    shared = ['kept']
    items = [shared] * n
    for i in range(n):
        items[i] = i
    return shared, items[0], items[-1]


assert keeps_shared(3000) == (['kept'], 0, 2999)


def negative_store(items, n):
    done = 0
    try:
        for i in range(1, n):
            items[-i] = True
            done += 1
    except IndexError as exc:
        return done, items[0], str(exc)
    return done, items[0], None


assert negative_store([0] * 2500, 3000) == (2500, True, 'list assignment index out of range')


# === math and random emitted inline ===
def inline_math(n):
    total = 0.0
    count = 0
    for i in range(n):
        x = i * 0.37 - 300.0
        total += math.sqrt(abs(x)) + math.fabs(x) + math.sqrt(i) + math.fabs(-i)
        count += math.floor(x) + math.ceil(x) + math.trunc(x) + math.floor(i) + math.ceil(-i)
    return total, count, math.sqrt(-0.0), math.fabs(-0.0)


assert inline_math(3000) == (5646005.218247643, 2292652, -0.0, 0.0)


def rounding_errors(value, n):
    try:
        for i in range(n):
            if i == n - 1:
                return math.floor(value), math.ceil(value), math.trunc(value)
            math.floor(1.5)
    except (ValueError, OverflowError) as exc:
        return str(exc)
    return None


assert rounding_errors(float('nan'), 3000) == 'cannot convert float NaN to integer'
assert rounding_errors(float('inf'), 3000) == 'cannot convert float infinity to integer'
assert rounding_errors(1e30, 3000) == (
    1000000000000000019884624838656,
    1000000000000000019884624838656,
    1000000000000000019884624838656,
)
assert rounding_errors(-(2.0**62), 3000) == (-4611686018427387904, -4611686018427387904, -4611686018427387904)
assert rounding_errors(-0.5, 3000) == (-1, 0, 0)


def nan_root(n):
    total = 0.0
    for i in range(n):
        total += math.sqrt(float('nan') if i == n - 1 else 1.0)
    return str(total)


assert nan_root(3000) == 'nan'


class FakeModule:
    def sqrt(self, x):
        return -1.0

    def random(self):
        return 5.0


def swap_modules():
    global math, random
    math = FakeModule()
    random = FakeModule()


def root(x):
    return math.sqrt(x)


def rebound_in_a_call(n):
    global math, random
    real_math, real_random = math, random
    roots = 0.0
    called = 0.0
    draws = 0.0
    for i in range(n):
        if i == 2000:
            swap_modules()
        roots += math.sqrt(4.0)
        called += root(9.0)
        draws += random.random()
    math, random = real_math, real_random
    return roots, called, draws > 5000.0


assert rebound_in_a_call(3000) == (3000.0, 5000.0, True)
assert math.sqrt(16.0) == 4.0


# === Literal squares and cubes ===
def small_powers(n):
    ints = 0
    floats = 0.0
    cubes = 0
    for i in range(n):
        x = i * 0.731 - 500.0
        ints += i**2 + (-i) ** 3
        floats += x**2 + i**2 * 0.5
        cubes += (i - 1500) ** 3
    return ints, floats, cubes


assert small_powers(3000) == (-20227506749500, 6766191392.680503, -3375000000)


def power_overflow(n, big):
    out = []
    for i in range(n):
        value = big if i == n - 1 else i
        out.append(value**2 if i % 2 else value**3)
    return out[-3:]


assert power_overflow(3000, 3037000500) == [8982009, 26946035992, 9223372037000250000]
assert power_overflow(3001, 2097152) == [26946035992, 8994001, 9223372036854775808]


def float_square_edges(n):
    try:
        for i in range(n):
            (1e200 if i == n - 1 else 1.5) ** 2
        raised = False
    except OverflowError:
        raised = True
    total = 0.0
    for i in range(n):
        total += (float('nan') if i == n - 1 else 2.0) ** 2
    return raised, str(total), (-0.0) ** 2, float('inf') ** 2 == float('inf')


assert float_square_edges(3000) == (True, 'nan', 0.0, True)
