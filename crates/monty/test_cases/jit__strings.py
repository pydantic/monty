# Loops and functions hot enough for the `jit` feature to compile, reading strings.
# Without the feature these run in the interpreter and must give the same results.

# === Iterating a string ===
text = 'the quick brown fox jumps over the lazy dog ' * 40
spaces = 0
for c in text:
    if c == ' ':
        spaces += 1
assert spaces == 360

vowels = 0
for c in text:
    if c in 'aeiou':
        vowels += 1
assert vowels == 440

others = 0
for c in text:
    if c not in 'aeiou ':
        others += 1
assert others == 960

# === ord and comparisons ===
total = 0
for c in text:
    total += ord(c)
assert total == 164840

upper = 0
for c in 'Hello World, This Is A Test' * 50:
    if 'A' <= c <= 'Z':
        upper += 1
assert upper == 300

before = 0
for c in text:
    if c < 'm':
        before += 1
    elif c >= 't':
        before += 2
assert before == 1680

# === Indexing and len ===
count = 0
for i in range(len(text)):
    if text[i] == 'o':
        count += 1
assert count == 160

back = 0
for i in range(1, len(text) + 1):
    if text[-i] != ' ':
        back += 1
assert back == 1400

i = 0
digits = 0
number = '31415926535897932384626433832795' * 20
while i < len(number):
    digits += ord(number[i]) - ord('0')
    i += 1
assert digits == 3100

# === Functions with string globals ===
alphabet = 'abcdefghijklmnopqrstuvwxyz'


def letter_score(n):
    score = 0
    for i in range(n):
        score += ord(alphabet[i % 26]) - 96
    return score


assert letter_score(1000) == 13416
assert letter_score(26) == 351


def count_char(n):
    found = 0
    for i in range(n):
        if alphabet[i % len(alphabet)] == 'e':
            found += 1
    return found


assert count_char(2600) == 100

# === String variables assigned in a loop ===
last = ''
longest = 0
climbs = 0
for c in text:
    if c > last:
        last = c
        climbs += 1
    longest += len(last)
assert last == 'z'
assert climbs == 5
assert longest == 1760

picked = 'a'
for i in range(len(text)):
    if text[i] != ' ':
        picked = text[i]
assert picked == 'g'

# === Truthiness ===
empty = ''
truthy = 0
for i in range(200):
    if alphabet:
        truthy += 1
    if not empty:
        truthy += 2
assert truthy == 600

# === Identity with None ===
hits = 0
for c in text:
    if c is not None:
        hits += 1
assert hits == 1760

# === Longer comparisons ===
word = 'lazy'
same = 0
for i in range(300):
    if word == 'lazy':
        same += 1
    if word != 'lazier':
        same += 1
    if word in text:
        same += 1
    if 'cat' in text:
        same += 100
    if '' in word:
        same += 1
    if word < 'lazz':
        same += 1
assert same == 1500

# === Non-ASCII strings stay in the interpreter ===
accented = 'héllo wörld ' * 100
wide = 0
for c in accented:
    if c == 'ö':
        wide += 1
assert wide == 100

codes = 0
for i in range(len(accented)):
    codes += ord(accented[i])
assert codes == 141500

mixed = ['ascii', 'héllo', 'plain', 'wörld'] * 60
lengths = 0
for item in mixed:
    for c in item:
        lengths += 1
assert lengths == 1200

# === A variable that changes from ASCII to non-ASCII ===
current = 'abc'
seen = 0
for i in range(300):
    if i == 150:
        current = 'ñandú'
    seen += len(current)
    if current[0] == 'ñ':
        seen += 1
assert seen == 1350

# === A string built in the loop is one object in every variable that holds it ===
prefix = 'x' * 40
for i in range(3000):
    built = prefix + 'suffix'
    alias = built
assert built is alias

for i in range(3000):
    first = prefix + 'suffix'
    second = prefix + 'suffix'
assert first == second
assert first is not second

# === Index errors ===
try:
    for i in range(100):
        alphabet[i]
    assert False, 'expected IndexError'
except IndexError as exc:
    assert str(exc) == 'string index out of range'
assert i == 26

try:
    for i in range(100):
        ord(text[0:2] if i > 50 else 'a')
    assert False, 'expected TypeError'
except TypeError as exc:
    assert str(exc) == 'ord() expected a character, but string of length 2 found'


# === Rebinding ord ===
def ord(c):
    return 1


rebound = 0
for c in alphabet * 20:
    rebound += ord(c)
assert rebound == 520
