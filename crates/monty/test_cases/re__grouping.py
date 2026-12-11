# Tests for the re (regular expression) module - capture groups and grouping

import re

# === Capture groups ===
m = re.search(r'(\w+)@(\w+)', 'user@host')
assert m is not None
assert m.group(0) == 'user@host'
assert m.group(1) == 'user'
assert m.group(2) == 'host'
assert m.groups() == ('user', 'host')

# === group start/end/span with capture groups ===
m = re.search(r'(\w+)@(\w+)', 'email: user@host here')
assert m is not None
assert m.start(0) == 7
assert m.end(0) == 16
assert m.start(1) == 7
assert m.end(1) == 11
assert m.span(1) == (7, 11)
assert m.start(2) == 12
assert m.end(2) == 16
assert m.span(2) == (12, 16)

# === re.findall() with one group ===
result = re.findall(r'(\d+)', 'a1 b22 c333')
assert result == ['1', '22', '333']

# === re.findall() with multiple groups ===
result = re.findall(r'(\w+)=(\w+)', 'a=1 b=2')
assert result == [('a', '1'), ('b', '2')]

# === re.split() with groups ===
# the text each group matched goes after the piece before the match
assert re.split(r'(,)', 'a,b,c') == ['a', ',', 'b', ',', 'c']
assert re.split(r'(\d+)', 'file10page2') == ['file', '10', 'page', '2', '']
assert re.split(r'([.!?])\s*', 'Hi. How are you? Fine!') == ['Hi', '.', 'How are you', '?', 'Fine', '!', '']
assert re.split(r'(?P<sign>[-+])', '1-2+3') == ['1', '-', '2', '+', '3']
assert re.split(r'(x)', 'xax') == ['', 'x', 'a', 'x', '']
assert re.split(r'(x)', '') == ['']
# every group gets an entry, None if it didn't take part in the match
assert re.split(r'(a)|b', 'xaybz') == ['x', 'a', 'y', None, 'z']
assert re.split(r'((a)(b)?)', 'xaby a') == ['x', 'ab', 'a', 'b', 'y ', 'a', 'a', None, '']
# a non-capturing group adds nothing
assert re.split(r'(?:,)', 'a,b') == ['a', 'b']
# maxsplit counts splits, not entries
assert re.split(r'(,)', 'a,b,c', maxsplit=1) == ['a', ',', 'b,c']
assert re.split(r'(,)', 'a,b,c', maxsplit=-1) == ['a,b,c']
assert re.split(r'(b)', 'abcABC', flags=re.IGNORECASE) == ['a', 'b', 'cA', 'B', 'C']
p = re.compile(r'(\s+)')
assert p.split('a  b c') == ['a', '  ', 'b', ' ', 'c']
assert p.split('a  b c', maxsplit=1) == ['a', '  ', 'b c']


def natural_key(s):
    return [int(part) if part.isdigit() else part.lower() for part in re.split(r'(\d+)', s)]


assert sorted(['file10', 'file2', 'File1'], key=natural_key) == ['File1', 'file2', 'file10']

# === No groups: groups() returns empty tuple ===
m = re.search(r'\d+', '42')
assert m is not None
assert m.groups() == ()

# === Backreferences ===
m = re.search(r'(\w+)\s+\1', 'hello hello')
assert m is not None
assert m.group(0) == 'hello hello'
assert m.group(1) == 'hello'

# === Invalid group index ===
m = re.search(r'(\w+)', 'hello')
assert m is not None
try:
    m.group(2)
    assert False, 'Accessing invalid group index should raise IndexError'
except IndexError as e:
    assert str(e) == 'no such group'
try:
    m.group('foo')
    assert False, 'Accessing group with non-integer index should raise IndexError'
except IndexError as e:
    assert str(e) == 'no such group'

# === re.sub() replacement with backreferences ===
result = re.sub(r'(\w+)=(\w+)', r'\2=\1', 'a=1 b=2')
assert result == '1=a 2=b'

# === Negative group index ===
m = re.search(r'(\w+)', 'hello')
assert m is not None
try:
    m.group(-1)
    assert False, 'Negative group index should raise IndexError'
except IndexError as e:
    assert str(e) == 'no such group'

# === Out-of-range group index ===
m = re.search(r'(\w+)', 'hello')
assert m is not None
try:
    m.group(999)
    assert False, 'Out-of-range group index should raise IndexError'
except IndexError as e:
    assert str(e) == 'no such group'

# === Non-integer group argument: float ===
m = re.search(r'(\w+)', 'hello')
assert m is not None
try:
    m.group(1.5)
    assert False, 'Float group argument should raise IndexError'
except IndexError as e:
    assert str(e) == 'no such group'

# === Non-integer group argument: string ===
m = re.search(r'(\w+)', 'hello')
assert m is not None
try:
    m.group('1')
    assert False, 'String group argument should raise IndexError'
except IndexError as e:
    assert str(e) == 'no such group'

# === Non-integer group argument: None ===
m = re.search(r'(\w+)', 'hello')
assert m is not None
try:
    m.group(None)
    assert False, 'None group argument should raise IndexError'
except IndexError as e:
    assert str(e) == 'no such group'

# === Negative group index for start() ===
m = re.search(r'(\w+)@(\w+)', 'user@host')
assert m is not None
try:
    m.start(-1)
    assert False, 'Negative start index should raise IndexError'
except IndexError as e:
    assert str(e) == 'no such group'

# === Out-of-range group index for start() ===
m = re.search(r'(\w+)@(\w+)', 'user@host')
assert m is not None
try:
    m.start(999)
    assert False, 'Out-of-range start index should raise IndexError'
except IndexError as e:
    assert str(e) == 'no such group'

# === Non-integer argument for start() ===
m = re.search(r'(\w+)', 'hello')
assert m is not None
try:
    m.start(1.5)
    assert False, 'Float start argument should raise IndexError'
except IndexError as e:
    assert str(e) == 'no such group'

# === Negative group index for end() ===
m = re.search(r'(\w+)', 'hello')
assert m is not None
try:
    m.end(-2)
    assert False, 'Negative end index should raise IndexError'
except IndexError as e:
    assert str(e) == 'no such group'

# === Out-of-range group index for end() ===
m = re.search(r'(\w+)', 'hello')
assert m is not None
try:
    m.end(100)
    assert False, 'Out-of-range end index should raise IndexError'
except IndexError as e:
    assert str(e) == 'no such group'

# === Non-integer argument for end() ===
m = re.search(r'(\w+)', 'hello')
assert m is not None
try:
    m.end('0')
    assert False, 'String end argument should raise IndexError'
except IndexError as e:
    assert str(e) == 'no such group'

# === Negative group index for span() ===
m = re.search(r'(\w+)', 'hello')
assert m is not None
try:
    m.span(-1)
    assert False, 'Negative span index should raise IndexError'
except IndexError as e:
    assert str(e) == 'no such group'

# === Out-of-range group index for span() ===
m = re.search(r'(\w+)@(\w+)', 'user@host')
assert m is not None
try:
    m.span(5)
    assert False, 'Out-of-range span index should raise IndexError'
except IndexError as e:
    assert str(e) == 'no such group'

# === Non-integer argument for span() ===
m = re.search(r'(\w+)', 'hello')
assert m is not None
try:
    m.span(None)
    assert False, 'None span argument should raise IndexError'
except IndexError as e:
    assert str(e) == 'no such group'

# === Accessing unmatched optional group returns None ===
# Optional groups that don't match return None instead of raising an error
m = re.search(r'(\w+)?@(\w+)', '@host')
assert m is not None
assert m.group(1) is None
assert m.start(1) == -1
assert m.end(1) == -1
assert m.span(1) == (-1, -1)

# === Named group access with m.group('name') ===
m = re.search(r'(?P<first>\w+)\s+(?P<second>\w+)', 'hello world')
assert m is not None
assert m.group('first') == 'hello'
assert m.group('second') == 'world'
assert m.group(1) == 'hello'
assert m.group(2) == 'world'
assert m.group(0) == 'hello world'

# Named group with invalid name
try:
    m.group('nonexistent')
    assert False, 'non-existent named group should raise IndexError'
except IndexError as e:
    assert str(e) == 'no such group'

# === start(), end() and span() take group names too ===
assert m.start('first') == 0
assert m.end('first') == 5
assert m.span('second') == (6, 11)
m = re.search(r'(?P<first>\w+)?@(?P<second>\w+)', '@host')
assert m is not None
assert m.start('first') == -1
assert m.end('first') == -1
assert m.span('first') == (-1, -1)
assert m.span('second') == (1, 5)
for method in (m.start, m.end, m.span):
    try:
        method('nonexistent')
        assert False, 'non-existent named group should raise IndexError'
    except IndexError as e:
        assert str(e) == 'no such group'
# Names built at runtime past the inline string capacity are heap strings
m = re.search(r'(?P<a_long_group_name>\w+)', 'word')
assert m is not None
assert m.span('a_long_' + 'group_name') == (0, 4)
try:
    m.start('a_long_' + 'missing_name')
    assert False, 'non-existent named group should raise IndexError'
except IndexError as e:
    assert str(e) == 'no such group'

# === m.group() with multiple arguments ===
m = re.search(r'(\w+)\s+(\w+)\s+(\w+)', 'a b c')
assert m is not None
result = m.group(1, 2)
assert result == ('a', 'b')

result = m.group(1, 2, 3)
assert result == ('a', 'b', 'c')

result = m.group(0, 1)
assert result == ('a b c', 'a')

# === m.groupdict() ===
m = re.search(r'(?P<first>\w+)\s+(?P<second>\w+)', 'hello world')
assert m is not None
d = m.groupdict()
assert d == {'first': 'hello', 'second': 'world'}

# groupdict with no named groups
m = re.search(r'(\w+)\s+(\w+)', 'hello world')
assert m is not None
d = m.groupdict()
assert d == {}

# groupdict with unmatched optional named group
m = re.search(r'(?P<first>\w+)?@(?P<second>\w+)', '@host')
assert m is not None
d = m.groupdict()
assert d == {'first': None, 'second': 'host'}

# groupdict with default keyword argument
m = re.search(r'(?P<first>\w+)?@(?P<second>\w+)', '@host')
assert m is not None
d = m.groupdict(default='N/A')
assert d == {'first': 'N/A', 'second': 'host'}

# groupdict error cases
try:
    m.groupdict(wrong='N/A')
    assert False, 'groupdict wrong kwarg should raise'
except TypeError as e:
    assert str(e) == "groupdict() got an unexpected keyword argument 'wrong'", f'wrong: {e}'

try:
    m.groupdict('N/A', default='N/A')
    assert False, 'groupdict pos + kwarg should raise'
except TypeError as e:
    assert str(e) == 'groupdict() takes at most 1 argument (2 given)', f'dup: {e}'

# === m.groups(default) ===
m = re.search(r'(\w+)?@(\w+)(!)?', '@host')
assert m is not None
assert m.groups() == (None, 'host', None)
assert m.groups('N/A') == ('N/A', 'host', 'N/A')
assert m.groups(default=0) == (0, 'host', 0)
assert m.groups(None) == (None, 'host', None)
fill = []
assert m.groups(fill)[0] is fill
assert re.match(r'(a)', 'a').groups('N/A') == ('a',)

for call, message in [
    (lambda: m.groups(wrong='N/A'), "groups() got an unexpected keyword argument 'wrong'"),
    (lambda: m.groups('N/A', default='N/A'), 'groups() takes at most 1 argument (2 given)'),
    (lambda: m.groups(1, 2), 'groups() takes at most 1 argument (2 given)'),
]:
    try:
        call()
        assert False, 'expected TypeError'
    except TypeError as e:
        assert str(e) == message

# === Named group repeated zero times ===
# fancy-regex before 0.19.2 panicked building a match for this pattern
p = re.compile('(?P<n>a){0}')
m = p.match('b')
assert m is not None
assert m.span() == (0, 0)
assert m.group('n') is None
assert m.groupdict() == {'n': None}
assert re.findall('(?P<n>a){0}b', 'ab b') == ['', '']
assert re.sub('(?P<n>a){0}b', 'X', 'abb') == 'aXX'

# === m.expand(template) ===
m = re.match(r'(?P<first>\w+) (?P<opt>\w+)?(\w+)', 'hello world')
assert m is not None
assert m.expand('plain') == 'plain'
assert m.expand('') == ''
assert m.expand(r'\1-\3') == 'hello-d'
assert m.expand(r'\g<first>-\2-\3-\g<opt>') == 'hello-worl-d-worl'
assert m.expand(r'<\g<0>>') == '<hello world>'
assert m.expand(r'\g<01>') == 'hello'
assert m.expand(template=r'\g<first>') == 'hello'
assert re.Match.expand(m, r'\g<first>') == 'hello'
assert m.expand(r'a\nb\tc\\d\0\101\!') == 'a\nb\tc\\d\x00A\\!'

# Unmatched optional groups expand to empty
m_opt = re.match(r'(a)?(b)(?P<opt>c)?', 'b')
assert m_opt is not None
assert m_opt.expand(r'[\1][\2][\3][\g<opt>]') == '[][b][][]'

# Non-ASCII str captures
m_uni = re.match(r'(café) (日本語)', 'café 日本語')
assert m_uni is not None
assert m_uni.expand(r'\2-\1') == '日本語-café'

# Bytes matches and bytes templates (including non-UTF-8 bytes)
m_bytes = re.match(rb'(?P<hi>\xff)(a)?(\xfe)', b'\xff\xfe')
assert m_bytes is not None
assert m_bytes.expand(b'plain') == b'plain'
assert m_bytes.expand(rb'\3\2\1-\g<hi>') == b'\xfe\xff-\xff'
assert m_bytes.expand(rb'[\2]') == b'[]'

# Mixed str/bytes templates: literals and unmatched groups succeed, matched groups raise TypeError
assert m_opt.expand(b'hi') == b'hi'
assert m_opt.expand(rb'[\1]') == b'[]'
assert m_bytes.expand('hi') == 'hi'
assert m_bytes.expand(r'[\2]') == '[]'

for call, message in [
    (lambda: m_opt.expand(rb'\2'), 'sequence item 1: expected a bytes-like object, str found'),
    (lambda: m_opt.expand(rb'a\2'), 'sequence item 1: expected a bytes-like object, str found'),
    (lambda: m_opt.expand(rb'a\1\2'), 'sequence item 1: expected a bytes-like object, str found'),
    (lambda: m_opt.expand(rb'a\1b\2'), 'sequence item 2: expected a bytes-like object, str found'),
    (lambda: m_opt.expand(rb'\1b\2'), 'sequence item 2: expected a bytes-like object, str found'),
    (lambda: m_bytes.expand(r'a\2b\3'), 'sequence item 2: expected str instance, bytes found'),
    (lambda: m_opt.expand(123), 'decoding to str: need a bytes-like object, int found'),
    (lambda: m_bytes.expand(None), 'decoding to str: need a bytes-like object, NoneType found'),
    (lambda: m_opt.expand(), "expand() missing required argument 'template' (pos 1)"),
    (lambda: m_opt.expand(wrong=r'\2'), "expand() missing required argument 'template' (pos 1)"),
    (lambda: m_opt.expand(r'\2', wrong=1), 'expand() takes at most 1 argument (2 given)'),
    (lambda: m_opt.expand(r'\2', template=r'\2'), 'expand() takes at most 1 argument (2 given)'),
    (lambda: m_opt.expand(r'\2', r'\2'), 'expand() takes at most 1 argument (2 given)'),
]:
    try:
        call()
        assert False, f'expected TypeError: {message}'
    except TypeError as e:
        assert str(e) == message, f'expected {message!r}, got {str(e)!r}'

for bad_template, exc_type, message in [
    ('\\', re.PatternError, 'bad escape (end of pattern) at position 0'),
    (r'\q', re.PatternError, 'bad escape \\q at position 0'),
    (r'\9', re.PatternError, 'invalid group reference 9 at position 1'),
    (r'\g<9>', re.PatternError, 'invalid group reference 9 at position 3'),
    (r'\g<>', re.PatternError, 'missing group name at position 3'),
    (r'\g1', re.PatternError, 'missing < at position 2'),
    (r'\g<1', re.PatternError, 'missing >, unterminated name at position 3'),
    (r'\g<nope>', IndexError, "unknown group name 'nope'"),
]:
    try:
        m_opt.expand(bad_template)
        assert False, f'expected {exc_type.__name__} for {bad_template!r}'
    except exc_type as e:
        assert str(e) == message, f'expected {message!r}, got {str(e)!r}'
