# Loops over ints, floats and bools: the shapes the experimental native loop compiler
# (`jit` feature) takes over. Every result must match the bytecode interpreter's and CPython's,
# including where native code has to hand back: long ints, exceptions and changes of type.


# === int accumulation over range ===
def sum_range(n):
    total = 0
    for i in range(n):
        total += i * 2 + 1
    return total


assert sum_range(0) == 0
assert sum_range(10) == 100
assert sum_range(200_000) == 40_000_000_000


# === range with start, negative step and an empty range ===
def range_shapes():
    out = 0
    for i in range(5, 50, 7):
        out = out * 3 + i
    for i in range(20, -20, -3):
        out = out * 2 - i
    for i in range(10, 0):
        out = -1
    return out


assert range_shapes() == 151535591


# === while loop with branches ===
def collatz(n):
    steps = 0
    while n != 1:
        if n % 2 == 0:
            n = n // 2
        else:
            n = 3 * n + 1
        steps += 1
    return steps


assert collatz(27) == 111
assert collatz(837799) == 524


# === int overflow hands back to long ints mid-loop ===
def powers(n):
    x = 1
    for i in range(n):
        x = x * 3
    return x


assert powers(39) == 4052555153018976267
assert powers(40) == 12157665459056928801
assert powers(200) == 3**200


def add_overflow():
    x = 9223372036854775000
    i = 0
    while i < 2000:
        x += 1
        i += 1
    return x


assert add_overflow() == 9223372036854777000


def sub_overflow():
    x = -9223372036854775000
    i = 0
    while i < 2000:
        x -= 1
        i += 1
    return x


assert sub_overflow() == -9223372036854777000


def neg_min():
    x = -9223372036854775807 - 1
    out = 0
    for i in range(5):
        out = -x
    return out


assert neg_min() == 9223372036854775808


# === floor division and modulo follow the divisor's sign ===
def floor_ops():
    out = []
    a = -7
    while a <= 7:
        for b in range(-3, 4):
            if b != 0:
                out.append((a // b, a % b))
        a += 1
    return out


expected_floor = []
for a in [-7, -6, -5, -4, -3, -2, -1, 0, 1, 2, 3, 4, 5, 6, 7]:
    for b in [-3, -2, -1, 1, 2, 3]:
        expected_floor.append((a // b, a % b))
assert floor_ops() == expected_floor


def floor_sum():
    total = 0
    a = -50
    while a < 50:
        b = -7
        while b < 8:
            if b != 0:
                total = total * 3 + (a // b) * 5 + (a % b)
                total = total % 1000003
            b += 1
        a += 1
    return total


assert floor_sum() == 447447


def min_div():
    x = -9223372036854775807 - 1
    d = -1
    out = 0
    for i in range(4):
        out = x // d
    return out, x % d


assert min_div() == (9223372036854775808, 0)


# === division by zero raises from inside the loop ===
def div_zero(kind):
    seen = 0
    try:
        for i in range(5, -5, -1):
            seen += 1
            if kind == 0:
                seen += 10 // i
            elif kind == 1:
                seen += 10 % i
            elif kind == 2:
                seen += int(10 / i)
            else:
                seen += int(10.0 / i)
    except ZeroDivisionError:
        return seen, 'zero'
    return seen, None


assert div_zero(0) == (28, 'zero')
assert div_zero(1) == (9, 'zero')
assert div_zero(2) == (28, 'zero')
assert div_zero(3) == (28, 'zero')


# === float arithmetic and int/float mixing ===
def float_loop(n):
    x = 0.0
    i = 0
    while i < n:
        x = x * 0.5 + i / 3
        i += 1
    return x


assert float_loop(1000) == 665.3333333333334


def mixed(n):
    x = 1.5
    for i in range(n):
        x = (x + i) * 2 - i / 7
        if x > 1e6:
            x = x / 1e6
    return x


assert mixed(50) == 273.628729431295


def int_becomes_float():
    total = 0
    for i in range(20):
        total += i * 0.5
    return total


assert int_becomes_float() == 95.0
assert repr(int_becomes_float()) == '95.0'


def true_div_big():
    a = 9007199254740993
    out = 0.0
    for i in range(3):
        out = a / 3
    return out


assert true_div_big() == 9007199254740993 / 3


# === int/float comparison is exact ===
def exact_compare():
    big = 9007199254740993
    f = 9007199254740992.0
    hits = 0
    for i in range(4):
        if big == f:
            hits += 1
        if big > f:
            hits += 10
        if i < 2.5:
            hits += 100
    return hits


assert exact_compare() == 340


def nan_compare():
    nan = float('nan')
    out = 0
    for i in range(3):
        if nan != nan:
            out += 1
        if nan == nan:
            out += 10
        if nan < 1.0:
            out += 100
        if nan:
            out += 1000
    return out


assert nan_compare() == 3003


# === bit operations and shifts ===
def bits(n):
    x = 0x12345
    for i in range(n):
        x = ((x << 3) ^ (x >> 2) | i) & 0xFFFFFFFF
        x = ~x & 0xFFFFFFFF
    return x


assert bits(100) == 1404251156


def shift_overflow():
    x = 1
    for i in range(70):
        x = x << 1
    return x


assert shift_overflow() == 1 << 70


def shift_far():
    x = -12345
    out = 0
    n = 0
    while n < 80:
        out += x >> n
        n += 1
    return out


assert shift_far() == -24763


def shift_negative():
    out = 0
    try:
        for n in range(3, -3, -1):
            out += 100 >> n
    except ValueError as exc:
        return out, str(exc)
    return out, None


assert shift_negative() == (187, 'negative shift count')


# === bools and boolean operators ===
def flags(n):
    flag = False
    count = 0
    i = 0
    while i < n and count < 40:
        flag = not flag
        if flag or i % 5 == 0:
            count += 1
        i += 1
    return i, count, flag


assert flags(100) == (66, 40, False)


def chained(n):
    out = 0
    for i in range(n):
        if 10 <= i < 20 or i == 25:
            out += i
    return out


assert chained(40) == 170


def bool_value():
    x = 0
    seen = 0
    for i in range(6):
        y = x and i
        z = i or 7
        seen = seen * 10 + y + z
        x = i
    return seen


assert bool_value() == 714690


# === break, continue and else ===
def controls():
    out = 0
    for i in range(100):
        if i % 2:
            continue
        if i > 40:
            break
        out += i
    else:
        out = -1
    after = 0
    for i in range(5):
        after += i
    else:
        after += 100
    w = 0
    while w < 10:
        w += 1
        if w == 7:
            break
    else:
        w = -1
    return out, after, w, i


assert controls() == (420, 110, 7, 4)


# === nested loops ===
def nested(n):
    total = 0
    for i in range(n):
        for j in range(i):
            total += i * j
        k = 0
        while k < 3:
            total -= k
            k += 1
    return total


assert nested(60) == 1531165


# === a partly consumed range iterator ===
def shared_iterator():
    it = iter(range(10))
    first = next(it)
    total = 0
    for i in it:
        total += i
        if i == 6:
            break
    return first, total, list(it)


assert shared_iterator() == (0, 21, [7, 8, 9])


# === a variable assigned on only some paths ===
def maybe_assigned(n):
    for i in range(n):
        if i == 3:
            marker = i
    try:
        return marker
    except UnboundLocalError:
        return 'unbound'


assert maybe_assigned(3) == 'unbound'
assert maybe_assigned(10) == 3


def read_before_assign(n):
    total = 0
    try:
        for i in range(n):
            if i > 2:
                total += late
            if i == 5:
                late = 10
    except UnboundLocalError:
        return total, 'unbound'
    return total, None


assert read_before_assign(10) == (0, 'unbound')


# === a variable that changes type ===
def type_change(n):
    x = 0
    seen = []
    for i in range(n):
        if i == 4:
            x = 1.5
        elif i == 8:
            x = 'text'
        elif i == 12:
            x = 2
        if i % 4 == 3:
            seen.append(x)
        if i < 4 or i >= 12:
            x += 1
    return seen


assert type_change(16) == [3, 1.5, 'text', 5]


# === other values in the loop: lists, calls and strings ===
def with_list(n):
    items = []
    total = 0
    for i in range(n):
        sq = i * i
        if sq % 3 == 0:
            items.append(sq)
        total += len(items)
    return total, items[-1]


assert with_list(50) == (442, 2304)


def with_string(n):
    text = ''
    count = 0
    for i in range(n):
        count += i
        if i % 10 == 0:
            text += str(count)
    return text


assert with_string(35) == '055210465'


# === walrus and tuple assignment ===
def walrus(n):
    total = 0
    i = 0
    while (j := i * 2) < n:
        total += j
        i += 1
    return total, j


assert walrus(20) == (90, 20)


def fib(n):
    a, b = 0, 1
    for _ in range(n):
        a, b = b, a + b
    return a


assert fib(90) == 2880067194370816120
assert fib(100) == 354224848179261915075


# === module-level loops use globals ===
acc = 0
for k in range(3000):
    if k % 3 == 0:
        acc += k
    else:
        acc -= 1
assert acc == 1496500
assert k == 2999

limit = 5000
w = 0
steps = 0.0
while w < limit:
    w += 7
    steps += 0.25
assert (w, steps) == (5005, 178.75)


# === far more iterations than native code runs in one go ===
def long_loop(n):
    x = 0
    for i in range(n):
        x = (x + i) % 1000003
    return x


assert long_loop(300_000) == 715003


# === a generator's loop survives suspension ===
def gen(n):
    total = 0
    for i in range(n):
        total += i
        if i % 100 == 0:
            yield total


assert list(gen(350)) == [0, 5050, 20100, 45150]


# === a hot loop that is entered with one item ===
def only(items):
    total = 0
    for item in items:
        total += item
    return total


single = 0
for n in range(3000):
    single += only([n])
assert single == 4498500
assert only([1, 2, 3]) == 6

# === a list that ends exactly where native code returns to check the limits ===
fuel_total = 0
for value in [1] * 100000:
    fuel_total += value
assert fuel_total == 100000

# === a comprehension's own loop ===
evens = [n for n in range(5000) if n % 2 == 0]
assert len(evens) == 2500
assert evens[-1] == 4998
squares = {n: n * n for n in range(3000)}
assert squares[2999] == 8994001
