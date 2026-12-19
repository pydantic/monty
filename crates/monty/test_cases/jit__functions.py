# Cases for the experimental native compiler's function calls, nested ranges and tuples.
# They run in every build; `MONTY_JIT_THRESHOLD=2` with the `jit` feature compiles them.
def fib(n):
    if n <= 1:
        return n
    return fib(n - 1) + fib(n - 2)

def ffib(n):
    if n <= 1:
        return n * 1.5
    return ffib(n - 1) + ffib(n - 2)

def mixed(n):
    if n <= 0:
        return 0
    if n == 1:
        return 1.5
    return mixed(n - 1) + mixed(n - 2)

def none_or(n):
    if n % 3 == 0:
        return None
    return n

def is_even(n):
    if n == 0:
        return True
    return is_odd(n - 1)

def is_odd(n):
    if n == 0:
        return False
    return is_even(n - 1)

def deep(n):
    if n == 0:
        return 0
    return 1 + deep(n - 1)

def big(n):
    if n == 0:
        return 2**62
    return big(n - 1) * 2

def grid(n, m):
    t = 0
    for i in range(n):
        for j in range(i, m, 2):
            t += i * j
        for j in range(m, 0, -3):
            t -= j
    return t

def swap(n):
    a, b = 0, 1
    for _ in range(n):
        a, b = b, a + b
    return a

def triple(n):
    a, b, c = 1, 2, 3
    i = 0
    while i < n:
        a, b, c = c, a, b + a
        i += 1
    return (a, b, c)

G = 7
def uses_global(n):
    t = 0
    for i in range(n):
        t += G * i
    return t

def helper(x, y):
    return x * y + G

def calls(n):
    t = 0
    for i in range(n):
        t += helper(i, 3)
        if none_or(i) is None:
            t += 1
        if none_or(i) is not None:
            t -= 2
    return t

def brk(n):
    t = 0
    for i in range(n):
        for j in range(n):
            if j > i:
                break
            t += j
        else:
            t += 1000
    return t

def zero_step(n):
    t = 0
    for i in range(n):
        for j in range(0, 10, i - 5):
            t += j
    return t

# === Recursive functions ===
assert fib(22) == 17711
assert ffib(15) == 915.0
assert [fib(k) for k in range(8)] == [0, 1, 1, 2, 3, 5, 8, 13]
assert fib(True) is True
assert fib(3.0) == 2.0

# === Functions that return more than one type ===
assert mixed(12) == 216.0
assert [none_or(k) for k in range(5)] == [None, 1, 2, None, 4]

# === Mutual recursion ===
assert is_even(40) is True
assert is_odd(41) is True

# === Results that leave i64 ===
assert big(5) == 147573952589676412928

# === Nested range loops ===
assert grid(40, 60) == 523470
assert brk(40) == 11660

# === Tuple assignment ===
assert swap(80) == 23416728348467685
assert swap(100) == 354224848179261915075
assert triple(50) == (2314273, 1746993, 3065759)

# === Globals read by compiled functions ===
assert uses_global(1000) == 3496500
G = 2.5
assert uses_global(1000) == 1248750.0

# === Calls from loops, None identity ===
assert calls(200) == 60001.0
helper = lambda x, y: x - y
assert calls(200) == 19101

# === range() errors and the recursion limit ===
try:
    zero_step(10)
    assert False, 'expected ValueError'
except ValueError as exc:
    assert str(exc) == 'range() arg 3 must not be zero'

assert deep(30) == 30
try:
    deep(5000)
    assert False, 'expected RecursionError'
except RecursionError:
    pass
assert deep(35) == 35

# === Rebinding a builtin the loop used ===
range = lambda n: [n]
try:
    grid(3, 4)
    assert False, 'expected TypeError'
except TypeError:
    pass
