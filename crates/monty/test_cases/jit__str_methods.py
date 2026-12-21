# Loops hot enough for the `jit` feature to compile, calling string methods and building strings.
# Without the feature these run in the interpreter and must give the same results.

# === String concatenation ===
s = ''
for i in range(3000):
    s += 'x'
    s = s + 'ab'[i % 2]
assert len(s) == 6000
assert s[:6] == 'xaxbxa'

# === Splitting, stripping and parsing lines ===
rows = []
for i in range(2000):
    rows.append(
        '  Widget-'
        + 'abcdefghij'[i % 10]
        + ' ;  '
        + '0123456789'[i % 10]
        + '7 ; '
        + ('ACTIVE' if i % 3 else 'retired')
        + ' ; north  '
    )
count = 0
total = 0
for line in rows:
    parts = line.split(';')
    name = parts[0].strip()
    qty = int(parts[1].strip())
    state = parts[2].strip().lower()
    zone = parts[-1].strip()
    if state == 'active' and name.lower().startswith('widget') and 'north' in zone and zone.endswith('th'):
        count += 1
        total += qty
    assert len(parts) == 4
assert (count, total) == (1333, 69301)

# === Whitespace split, iteration over the parts, truthiness ===
text = ' a bb  ccc \t dddd '
n = 0
m = 0
for i in range(3000):
    for word in text.split():
        n += len(word)
    if text.split():
        m += 1
    if not ''.split():
        m += 1
assert (n, m) == (30000, 6000)

# === Int() fallbacks: underscores, long ints, errors ===
vals = ['12', ' 7 ', '-3', '+4', '1_000', '99999999999999999999']
t = 0
for i in range(3000):
    t += int(vals[i % 6]) % 1000
assert t == 500 * (12 + 7 + 997 + 4 + 0 + 999)
try:
    for i in range(3000):
        t += int('12' if i < 2500 else 'x1')
    assert False, 'expected ValueError'
except ValueError as e:
    assert str(e) == "invalid literal for int() with base 10: 'x1'"

# === A string list kept in a variable past the loop, and lists of strings ===
kept = None
names = ['alpha', 'be', 'gamma delta', 'x' * 40]
got = 0
for i in range(3000):
    kept = names[i % 4].split(' ')
    got += len(kept[0]) + len(names[i % 4])
assert kept == ['x' * 40]
assert got == 750 * (5 + 5 + 2 + 2 + 5 + 11 + 40 + 40)
out = []
for name in names * 600:
    out.append(name.lower() + '!')
assert out[:4] == ['alpha!', 'be!', 'gamma delta!', 'x' * 40 + '!']
assert len(out) == 2400

# === Empty separator raises ===
try:
    for i in range(3000):
        kept = 'abc'.split('' if i == 2999 else 'b')
    assert False, 'expected ValueError'
except ValueError as e:
    assert str(e) == 'empty separator'

# === Large strings pass the arena limit ===
big = 'y' * 300_000
z = 0
for i in range(2000):
    z += len(big + big)
assert z == 2000 * 600_000

# === Strings read from a list keep their identity ===
long_a = 'a' * 50 + 'A'
long_b = 'b' * 50 + ' x'
names = [long_a, long_b, 'short']
out = []
last = None
for i in range(3000):
    name = names[i % 3]
    out.append(name)
    last = name
assert out[0] is names[0]
assert out[1] is long_b
assert last is names[2999 % 3]

# === Strip and split that change nothing, and lower, which always copies ===
parts = None
stripped = None
lowered = None
for i in range(3000):
    parts = names[0].split(';')
    stripped = names[0].strip()
    lowered = names[1].lower()
assert parts == [long_a]
assert stripped == long_a
assert lowered == long_b
assert lowered is not long_b
