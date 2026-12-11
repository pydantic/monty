# === Phase 1: Simple transformations ===

# lower()
assert 'HELLO'.lower() == 'hello'
assert 'Hello World'.lower() == 'hello world'
assert 'hello'.lower() == 'hello'
assert ''.lower() == ''
assert '123'.lower() == '123'
assert 'ΣΑΣ'.lower() == 'σας'
assert 'ΑΣ́'.lower() == 'ας́'
assert 'Σ1'.lower() == 'σ1'
assert 'AΣ1'.lower() == 'aς1'
assert 'İ'.lower() == 'i\u0307'

# upper()
assert 'hello'.upper() == 'HELLO'
assert 'Hello World'.upper() == 'HELLO WORLD'
assert 'HELLO'.upper() == 'HELLO'
assert ''.upper() == ''
assert '123'.upper() == '123'
assert 'ßﬁŉ'.upper() == 'SSFIʼN'
assert 'ა'.upper() == 'Ა'

# capitalize()
assert 'hello'.capitalize() == 'Hello'
assert 'HELLO'.capitalize() == 'Hello'
assert 'hELLO wORLD'.capitalize() == 'Hello world'
assert ''.capitalize() == ''
assert '123abc'.capitalize() == '123abc'
assert 'ΣΑΣ ΣΑΣ'.capitalize() == 'Σας σας'
assert 'ΣΣ'.capitalize() == 'Σς'
assert 'ß'.capitalize() == 'Ss'
assert 'ǆemal'.capitalize() == 'ǅemal'
assert 'ᾳ'.capitalize() == 'ᾼ'
assert 'ﬁsh'.capitalize() == 'Fish'

# title()
assert 'hello world'.title() == 'Hello World'
assert 'HELLO WORLD'.title() == 'Hello World'
assert "they're".title() == "They'Re"
assert ''.title() == ''
assert '123 abc'.title() == '123 Abc'
assert 'ΣΑΣ'.title() == 'Σας'
assert 'ΑΣ ΑΣ.'.title() == 'Ας Ας.'
assert 'ǆemal ǆemal'.title() == 'ǅemal ǅemal'
assert 'ﬁsh'.title() == 'Fish'
assert 'ßa'.title() == 'Ssa'
assert 'ა'.title() == 'ა'
assert 'a中b'.title() == 'A中B'
assert 'aαb'.title() == 'Aαb'
assert 'a\u0301b'.title() == 'A\u0301B'
assert 'ⅰx'.title() == 'Ⅰx'
assert 'ª b'.title() == 'ª B'
assert 'x1y'.title() == 'X1Y'
assert 'ⓐb'.title() == 'Ⓐb'

# swapcase()
assert 'Hello World'.swapcase() == 'hELLO wORLD'
assert 'HELLO'.swapcase() == 'hello'
assert 'hello'.swapcase() == 'HELLO'
assert ''.swapcase() == ''
assert 'ΣΑΣ σ'.swapcase() == 'σας Σ'
assert 'σας'.swapcase() == 'ΣΑΣ'
assert 'ǅ'.swapcase() == 'ǅ'
assert 'ß'.swapcase() == 'SS'
assert 'ﬁ'.swapcase() == 'FI'
assert 'İı'.swapcase() == 'i\u0307I'
assert 'ⓐⒶ'.swapcase() == 'Ⓐⓐ'
assert 'ⅰⅠ'.swapcase() == 'Ⅰⅰ'

# casefold()
assert 'Hello'.casefold() == 'hello'
assert 'HELLO'.casefold() == 'hello'
assert ''.casefold() == ''
assert '123\x00ABC\x7f'.casefold() == '123\x00abc\x7f'
assert 'ς'.casefold() == 'σ'
assert 'ΣΑΣ'.casefold() == 'σασ'
assert 'Straße ẞ'.casefold() == 'strasse ss'
assert 'ﬁﬃ'.casefold() == 'fiffi'
assert 'µſ'.casefold() == 'μs'
assert 'Ꭰꭰ'.casefold() == 'ᎠᎠ'
assert 'ᾀ'.casefold() == 'ἀι'
assert 'ŉ'.casefold() == 'ʼn'
assert 'Iİıi'.casefold() == 'ii\u0307ıi'
assert 'ÉE\u0301'.casefold() == 'ée\u0301'
assert 'ß\x00Σ'.casefold() == 'ss\x00σ'
assert '\U00010400'.casefold() == '\U00010428'
assert 'ΐ'.casefold() == 'ι\u0308\u0301'
assert 'ﬗ'.casefold() == 'մխ'
assert '\u212a\u2126\u212b'.casefold() == 'k\u03c9\u00e5'
assert 'ǅǈǋǲ'.casefold() == 'ǆǉǌǳ'

# long inputs take the resource-checked path
assert ('ΐ' * 5000).upper() == '\u0399\u0308\u0301' * 5000
assert ('aΣ ' * 4000).lower() == 'aς ' * 4000
assert ('ɐß İx ' * 2000).title() == 'Ɐß İx ' * 2000
assert ('ɐß İx ' * 2000).swapcase() == 'ⱯSS i̇X ' * 2000
assert ('ǅx' * 6000).capitalize() == 'ǅx' + 'ǆx' * 5999
assert ('ẞΣ ' * 4000).casefold() == 'ssσ ' * 4000

# === Phase 2: Predicate methods ===

# isalpha()
assert '\u0301'.isalpha() == False
assert 'a\u0301'.isalpha() == False
assert 'Ⅰ'.isalpha() == False
assert 'ⓐ'.isalpha() == False
assert 'ǅ'.isalpha() == True
assert 'ª'.isalpha() == True
assert 'hello'.isalpha() == True
assert 'Hello'.isalpha() == True
assert ''.isalpha() == False
assert 'hello123'.isalpha() == False
assert 'hello world'.isalpha() == False

# isdigit()
assert '⑩'.isdigit() == False
assert '፩'.isdigit() == True
assert '❶'.isdigit() == True
assert '一'.isdigit() == False
assert '²'.isdigit() == True
assert '123'.isdigit() == True
assert ''.isdigit() == False
assert '123abc'.isdigit() == False
assert '12 34'.isdigit() == False

# isalnum()
assert 'a\u0301'.isalnum() == False
assert 'Ⅰ'.isalnum() == True
assert '一'.isalnum() == True
assert 'hello123'.isalnum() == True
assert 'hello'.isalnum() == True
assert '123'.isalnum() == True
assert ''.isalnum() == False
assert 'hello 123'.isalnum() == False

# isnumeric()
assert '一二三十百万'.isnumeric() == True
assert '⑩'.isnumeric() == True
assert 'Ⅰ'.isnumeric() == True
assert '123'.isnumeric() == True
assert ''.isnumeric() == False
assert '123abc'.isnumeric() == False

# isspace()
assert '\x1c\x1d\x1e\x1f'.isspace() == True
assert '\x85\xa0\u2028'.isspace() == True
assert '\u200b'.isspace() == False
# split() and strip() share the definition
assert 'a\x1cb\x1fc'.split() == ['a', 'b', 'c']
assert 'a\x1cb'.split(None, 1) == ['a', 'b']
assert 'a\x1cb'.rsplit(None, 1) == ['a', 'b']
assert '\x1fa\x1f'.strip() == 'a'
assert '\x1fa\x1f'.lstrip() == 'a\x1f'
assert '\x1fa\x1f'.rstrip() == '\x1fa'
assert '   '.isspace() == True
assert '\t\n'.isspace() == True
assert ''.isspace() == False
assert ' a '.isspace() == False

# islower()
assert 'hello'.islower() == True
assert 'Hello'.islower() == False
assert ''.islower() == False
assert '123'.islower() == False
assert 'hello123'.islower() == True

# isupper()
assert 'HELLO'.isupper() == True
assert 'Hello'.isupper() == False
assert ''.isupper() == False
assert '123'.isupper() == False
assert 'HELLO123'.isupper() == True

# isascii()
assert 'hello'.isascii() == True
assert ''.isascii() == True
assert '\x00\x7f'.isascii() == True

# isdecimal()
assert '𝟎𝟿'.isdecimal() == True
assert '\U00010d40'.isdecimal() == True
assert '²'.isdecimal() == False
assert '123'.isdecimal() == True
assert ''.isdecimal() == False
assert '123abc'.isdecimal() == False

# === Phase 3: Search methods ===

# find()
assert 'hello'.find('l') == 2
assert 'hello'.find('ll') == 2
assert 'hello'.find('x') == -1
assert 'hello'.find('') == 0
assert 'hello'.find('l', 3) == 3
assert 'hello'.find('l', 0, 3) == 2

# find()/startswith() with i64::MIN start/end — regression: `-index` on i64::MIN used to panic
_I64_MIN = -(2**63)
assert 'hello'.find('h', _I64_MIN) == 0
assert 'hello'.find('h', 0, _I64_MIN) == -1
assert 'hello'.startswith('h', _I64_MIN) == True
assert 'hello'.startswith('h', _I64_MIN, _I64_MIN) == False

# rfind()
assert 'hello'.rfind('l') == 3
assert 'hello'.rfind('x') == -1
assert 'hello'.rfind('l', 0, 3) == 2

# index()
assert 'hello'.index('l') == 2
assert 'hello'.index('ll') == 2

# rindex()
assert 'hello'.rindex('l') == 3

# count()
assert 'hello'.count('l') == 2
assert 'hello'.count('ll') == 1
assert 'hello'.count('x') == 0
assert 'hello'.count('') == 6
# matches straddling and ending past the 64 KiB scan chunk boundary
assert ('a' * 65535 + 'bcd' + 'a' * 10).count('abcd') == 1
assert ('xy' * 70000).count('xyx') == 35000
assert ('a' * 65537).count('aa') == 32768
assert ('ab' * 40000).count('b') == 40000
assert 'aaa'.count('a') == 3

# startswith()
assert 'hello'.startswith('he') == True
assert 'hello'.startswith('lo') == False
assert 'hello'.startswith('') == True
assert 'hello'.startswith('ell', 1) == True

# endswith()
assert 'hello'.endswith('lo') == True
assert 'hello'.endswith('he') == False
assert 'hello'.endswith('') == True
assert 'hello'.endswith('ell', 0, 4) == True

# A start past the end, or past `end`, finds nothing, not even ''
assert 'hello'.find('', 5) == 5
assert 'hello'.find('', 6) == -1
assert 'hello'.find('', 3, 2) == -1
assert 'hello'.find('', 2**63) == -1
assert 'hello'.rfind('', 6) == -1
assert 'hello'.count('', 5) == 1
assert 'hello'.count('', 6) == 0
assert 'hello'.count('', -1, -2) == 0
assert 'hello'.startswith('', 6) == False
assert 'hello'.endswith('', 3, 2) == False
assert 'hello'.endswith(('x', ''), 3, 2) == False
for search in (lambda: 'hello'.index('', 6), lambda: 'hello'.rindex('', 3, 2)):
    try:
        search()
        assert False, 'expected ValueError'
    except ValueError as e:
        assert str(e) == 'substring not found'
# The affix is still checked
try:
    'hello'.startswith(1, 6)
    assert False, 'expected TypeError'
except TypeError as e:
    assert str(e) == 'startswith first arg must be str or a tuple of str, not int'
try:
    'hello'.endswith(('', 1), 3, 2)
    assert False, 'expected TypeError'
except TypeError as e:
    assert str(e) == 'tuple for endswith must only contain str, not int'
# A bad start or end raises before anything is searched
for search in (
    lambda: 'hello'.rfind('l', 'x'),
    lambda: 'hello'.index('l', None, 'x'),
    lambda: 'hello'.rindex('l', 0, 'x'),
    lambda: 'hello'.count('l', 'x'),
):
    try:
        search()
        assert False, 'expected TypeError'
    except TypeError as e:
        assert str(e) == 'slice indices must be integers or have an __index__ method'

# === Phase 4: Strip/trim methods ===

# strip()
assert '  hello  '.strip() == 'hello'
assert 'xxhelloxx'.strip('x') == 'hello'
assert 'hello'.strip() == 'hello'
assert ''.strip() == ''
assert '   '.strip() == ''

# lstrip()
assert '  hello  '.lstrip() == 'hello  '
assert 'xxhello'.lstrip('x') == 'hello'
assert 'hello'.lstrip() == 'hello'

# rstrip()
assert '  hello  '.rstrip() == '  hello'
assert 'helloxx'.rstrip('x') == 'hello'
assert 'hello'.rstrip() == 'hello'

# removeprefix()
assert 'hello world'.removeprefix('hello ') == 'world'
assert 'hello world'.removeprefix('world') == 'hello world'
assert 'hello'.removeprefix('') == 'hello'

# removesuffix()
assert 'hello world'.removesuffix(' world') == 'hello'
assert 'hello world'.removesuffix('hello') == 'hello world'
assert 'hello'.removesuffix('') == 'hello'

# === Phase 5: Split methods ===

# split()
assert 'a b c'.split() == ['a', 'b', 'c']
assert 'a,b,c'.split(',') == ['a', 'b', 'c']
assert 'a,b,c'.split(',', 1) == ['a', 'b,c']
assert '  a  b  '.split() == ['a', 'b']
assert 'hello'.split('x') == ['hello']
assert 'aa<>bb<><>'.split('<>') == ['aa', 'bb', '', '']
assert '　alpha beta  '.split(maxsplit=0) == ['alpha beta  ']
assert '　alpha beta  '.split(maxsplit=1) == ['alpha', 'beta  ']
assert '　  '.split(maxsplit=1) == []

# rsplit()
assert 'a b c'.rsplit() == ['a', 'b', 'c']
assert 'a,b,c'.rsplit(',') == ['a', 'b', 'c']
assert 'a,b,c'.rsplit(',', 1) == ['a,b', 'c']
assert '<><>alpha<>beta<><>'.rsplit('<>') == ['', '', 'alpha', 'beta', '', '']
assert '  alpha beta　'.rsplit(maxsplit=0) == ['  alpha beta']
assert '　  '.rsplit(maxsplit=1) == []
# Multi-byte whitespace must not panic on UTF-8 boundary (U+00A0, U+3000).
assert 'hello world'.rsplit(maxsplit=1) == ['hello', 'world']
assert 'a　b　c'.rsplit(maxsplit=1) == ['a　b', 'c']
assert 'a b c'.rsplit(maxsplit=2) == ['a', 'b', 'c']
assert 'a b c'.rsplit(maxsplit=0) == ['a b c']
# Runs of whitespace count as one separator.
assert 'a  b'.rsplit(maxsplit=2) == ['a', 'b']
assert 'a\xa0\xa0b'.rsplit(maxsplit=2) == ['a', 'b']
assert '  a  b  '.rsplit(maxsplit=1) == ['  a', 'b']
# Overlapping separators match from the splitting end.
assert 'aaa'.split('aa') == ['', 'a']
assert 'ñañaña'.rsplit('aña', 1) == ['ñañ', '']


class RaisingIndex:
    def __index__(self):
        raise RuntimeError('index')


# `maxsplit` converts before `sep` is type-checked.
try:
    'abc'.split(1, RaisingIndex())
    assert False, 'expected RuntimeError'
except RuntimeError as exc:
    assert str(exc) == 'index'

# splitlines()
assert 'a\nb\nc'.splitlines() == ['a', 'b', 'c']
assert 'a\nb\nc'.splitlines(True) == ['a\n', 'b\n', 'c']
assert 'a\r\nb'.splitlines() == ['a', 'b']
assert ''.splitlines() == []

# All Python line boundaries, including multi-byte Unicode separators.
for boundary in ['\n', '\r', '\r\n', '\v', '\f', '\x1c', '\x1d', '\x1e', '\x85', '\u2028', '\u2029']:
    for first, last in [('a', 'b'), ('é', '🐍')]:
        text = first + boundary + last
        assert text.splitlines() == [first, last]
        assert text.splitlines(keepends=True) == [first + boundary, last]
    assert boundary.splitlines() == ['']
    assert boundary.splitlines(True) == [boundary]
    assert (boundary * 2).splitlines() == ['', '']
    assert (boundary * 2).splitlines(True) == [boundary, boundary]
    assert ('a' + boundary).splitlines() == ['a']
    assert ('a' + boundary).splitlines(True) == ['a' + boundary]

mixed_lines = 'a\r\n\u2028b\x85c\vd\fe\x1cf\x1dg\x1eh\u2029'
assert mixed_lines.splitlines() == ['a', '', 'b', 'c', 'd', 'e', 'f', 'g', 'h']
assert mixed_lines.splitlines(True) == ['a\r\n', '\u2028', 'b\x85', 'c\v', 'd\f', 'e\x1c', 'f\x1d', 'g\x1e', 'h\u2029']
# Whitespace and UTF-8 bytes resembling separators are not themselves line boundaries.
assert 'a\t b\x1fc\xa0d\u2003e\u200bf\u0084g\u0086h\u2027i\u202aj'.splitlines() == [
    'a\t b\x1fc\xa0d\u2003e\u200bf\u0084g\u0086h\u2027i\u202aj'
]
assert 'ą測'.splitlines() == ['ą測']

# partition()
assert 'hello world'.partition(' ') == ('hello', ' ', 'world')
assert 'hello'.partition('x') == ('hello', '', '')
assert 'hello world test'.partition(' ') == ('hello', ' ', 'world test')

# rpartition()
assert 'hello world'.rpartition(' ') == ('hello', ' ', 'world')
assert 'hello'.rpartition('x') == ('', '', 'hello')
assert 'hello world test'.rpartition(' ') == ('hello world', ' ', 'test')

# === Phase 6: Replace/modify methods ===

# replace()
assert 'hello'.replace('l', 'L') == 'heLLo'
assert 'hello'.replace('l', 'L', 1) == 'heLlo'
assert 'hello'.replace('x', 'y') == 'hello'
assert 'aaa'.replace('a', 'b') == 'bbb'
assert ''.replace('a', 'b') == ''
assert 'é猫'.replace('', '-') == '-é-猫-'
assert 'é猫'.replace('', '-', 2) == '-é-猫'
assert 'é猫'.replace('', '-', 0) == 'é猫'

# center()
assert 'hi'.center(6) == '  hi  '
assert 'hi'.center(6, '-') == '--hi--'
assert 'hi'.center(2) == 'hi'
assert 'hi'.center(1) == 'hi'
# odd padding goes on the left only when the width is also odd, as in CPython
assert 'hi'.center(5) == '  hi '
assert 'hi'.center(5, '*') == '**hi*'
assert 'abc'.center(6) == ' abc  '
assert 'a'.center(4, '-') == '-a--'

# ljust()
assert 'hi'.ljust(6) == 'hi    '
assert 'hi'.ljust(6, '-') == 'hi----'
assert 'hi'.ljust(2) == 'hi'

# rjust()
assert 'hi'.rjust(6) == '    hi'
assert 'hi'.rjust(6, '-') == '----hi'
assert 'hi'.rjust(2) == 'hi'

# zfill()
assert '42'.zfill(5) == '00042'
assert '-42'.zfill(5) == '-0042'
assert '+42'.zfill(5) == '+0042'
assert '42'.zfill(2) == '42'
assert ''.zfill(3) == '000'

# === Phase 7: Additional tests for Python compatibility ===

# startswith/endswith with tuple
assert 'hello'.startswith(('he', 'lo')) == True
assert 'hello'.startswith(('lo', 'he')) == True
assert 'hello'.startswith(('x', 'y')) == False
assert 'hello'.endswith(('he', 'lo')) == True
assert 'hello'.endswith(('lo', 'he')) == True
assert 'hello'.endswith(('x', 'y')) == False
assert 'hello'.startswith(('ell',), 1) == True

# startswith/endswith affix validation matches CPython: tuple elements are
# validated lazily and in order, so a match short-circuits before later
# elements are type-checked
assert 'hello'.startswith(('he', 1)) == True
assert 'hello'.endswith(('lo', 1)) == True
try:
    'hello'.startswith(('xx', 1))
    assert False, 'expected startswith invalid tuple element to raise'
except TypeError as exc:
    assert str(exc) == 'tuple for startswith must only contain str, not int'
try:
    'hello'.endswith((1, 'lo'))
    assert False, 'expected endswith invalid element before match to raise'
except TypeError as exc:
    assert str(exc) == 'tuple for endswith must only contain str, not int'
try:
    'hello'.startswith(42)
    assert False, 'expected startswith non-str affix to raise'
except TypeError as exc:
    assert str(exc) == 'startswith first arg must be str or a tuple of str, not int'
try:
    'hello'.endswith(None)
    assert False, 'expected endswith None affix to raise'
except TypeError as exc:
    assert str(exc) == 'endswith first arg must be str or a tuple of str, not NoneType'

# bad start/end indices raise before the affix is inspected, with CPython's message
try:
    'hello'.startswith(42, 'x')
    assert False, 'expected startswith bad start to raise'
except TypeError as exc:
    assert str(exc) == 'slice indices must be integers or have an __index__ method'
try:
    'hello'.endswith(('lo', 1), None, 'x')
    assert False, 'expected endswith bad end to raise'
except TypeError as exc:
    assert str(exc) == 'slice indices must be integers or have an __index__ method'

# bool is accepted as a slice index (int subtype)
assert 'hello'.startswith('ello', True) == True
assert 'hello'.count('l', True) == 2

# find/rfind/index/rindex/count with None as start/end
assert 'hello'.find('l', None) == 2
assert 'hello'.find('l', None, None) == 2
assert 'hello'.find('l', 0, None) == 2
assert 'hello'.rfind('l', None, None) == 3
assert 'hello'.count('l', None, None) == 2
assert 'hello'.startswith('he', None) == True
assert 'hello'.endswith('lo', None, None) == True

# strip with None
assert '  hello  '.strip(None) == 'hello'
assert '  hello  '.lstrip(None) == 'hello  '
assert '  hello  '.rstrip(None) == '  hello'

# === Phase 8: Keyword argument tests ===

# split with keyword args
assert 'a,b,c'.split(sep=',') == ['a', 'b', 'c']
assert 'a,b,c'.split(',', maxsplit=1) == ['a', 'b,c']
assert 'a,b,c'.split(sep=',', maxsplit=1) == ['a', 'b,c']

# rsplit with keyword args
assert 'a,b,c'.rsplit(sep=',') == ['a', 'b', 'c']
assert 'a,b,c'.rsplit(',', maxsplit=1) == ['a,b', 'c']
assert 'a,b,c'.rsplit(sep=',', maxsplit=1) == ['a,b', 'c']

# splitlines with keyword args
assert 'a\nb\nc'.splitlines(keepends=True) == ['a\n', 'b\n', 'c']
assert 'a\nb\nc'.splitlines(keepends=False) == ['a', 'b', 'c']

# replace with keyword args
assert 'aaa'.replace('a', 'b', count=2) == 'bba'

# === Phase 9: Additional methods ===

# encode()
assert 'hello'.encode() == b'hello'
assert 'hello'.encode('utf-8') == b'hello'
assert 'hello'.encode('utf8') == b'hello'
assert 'hello'.encode('utf_8') == b'hello'
assert 'hello'.encode('UTF-8') == b'hello'
assert ''.encode() == b''
assert 'hello'.encode('utf-8', 'strict') == b'hello'

# === encode() with the 'ascii' codec ===
assert 'hello'.encode('ascii') == b'hello'
assert 'hello'.encode('us-ascii') == b'hello'
assert 'hello'.encode('us_ascii') == b'hello'
assert 'hello'.encode('US_ASCII') == b'hello'
assert 'hello'.encode('ASCII') == b'hello'
assert 'héllo wörld ⚡'.encode('ascii', 'ignore') == b'hllo wrld '
assert 'héllo wörld ⚡'.encode('ascii', 'replace') == b'h?llo w?rld ?'
assert 'héllo wörld ⚡'.encode('ascii', 'backslashreplace') == b'h\\xe9llo w\\xf6rld \\u26a1'
# Non-BMP characters (> U+FFFF) escape via the \Uxxxxxxxx form, not \uxxxx.
assert 'a\U0001f600b'.encode('ascii', 'backslashreplace') == b'a\\U0001f600b'
# The 'ignore' handler round-trips through decode('ascii') since only ASCII bytes remain.
assert 'café — 日本語 test'.encode('ascii', 'ignore').decode('ascii') == 'caf   test'

# strict (the default) raises UnicodeEncodeError, a ValueError subclass, with CPython's exact wording.
try:
    'héllo'.encode('ascii')
    assert False, 'encode ascii of non-ascii string should error'
except ValueError as e:
    assert isinstance(e, UnicodeEncodeError)
    assert type(e).__name__ == 'UnicodeEncodeError', f'exception type name: {type(e).__name__}'
    assert str(e) == "'ascii' codec can't encode character '\\xe9' in position 1: ordinal not in range(128)", (
        f'encode ascii strict single-char message: {e}'
    )
try:
    'aéöbé'.encode('ascii')
    assert False, 'encode ascii of non-ascii string should error'
except UnicodeEncodeError as e:
    assert str(e) == "'ascii' codec can't encode characters in position 1-2: ordinal not in range(128)", (
        f'encode ascii strict multi-char range message: {e}'
    )

# Boundary: the bad character at the very start (position 0) of the string.
try:
    'éxyz'.encode('ascii')
    assert False, 'encode ascii of non-ascii string should error'
except UnicodeEncodeError as e:
    assert str(e) == "'ascii' codec can't encode character '\\xe9' in position 0: ordinal not in range(128)", (
        f'encode ascii strict bad char at position 0: {e}'
    )
# Boundary: the bad character at the very end of the string.
try:
    'xyzé'.encode('ascii')
    assert False, 'encode ascii of non-ascii string should error'
except UnicodeEncodeError as e:
    assert str(e) == "'ascii' codec can't encode character '\\xe9' in position 3: ordinal not in range(128)", (
        f'encode ascii strict bad char at last position: {e}'
    )
# Boundary: a single-character string that is itself non-ascii.
try:
    'é'.encode('ascii')
    assert False, 'encode ascii of non-ascii string should error'
except UnicodeEncodeError as e:
    assert str(e) == "'ascii' codec can't encode character '\\xe9' in position 0: ordinal not in range(128)", (
        f'encode ascii strict single-char string: {e}'
    )

# xmlcharrefreplace substitutes decimal XML character references.
assert 'héllo ⚡'.encode('ascii', 'xmlcharrefreplace') == b'h&#233;llo &#9889;'
assert 'a\U0001f600b'.encode('ascii', 'xmlcharrefreplace') == b'a&#128512;b'
# namereplace substitutes \N{...} escapes, falling back to backslash escapes
# for characters with no Unicode name (e.g. C1 controls).
assert 'héllo ⚡'.encode('ascii', 'namereplace') == b'h\\N{LATIN SMALL LETTER E WITH ACUTE}llo \\N{HIGH VOLTAGE SIGN}'
assert '一'.encode('ascii', 'namereplace') == b'\\N{CJK UNIFIED IDEOGRAPH-4E00}'
assert 'a\x80\x9fb'.encode('ascii', 'namereplace') == b'a\\x80\\x9fb'
# surrogateescape/surrogatepass only special-case lone surrogates, which a
# valid str can never contain here, so they re-raise exactly like strict.
assert 'hello'.encode('ascii', 'surrogateescape') == b'hello'
assert 'hello'.encode('ascii', 'surrogatepass') == b'hello'
try:
    'héllo'.encode('ascii', 'surrogateescape')
    assert False, 'encode ascii surrogateescape of non-ascii string should error'
except UnicodeEncodeError as e:
    assert str(e) == "'ascii' codec can't encode character '\\xe9' in position 1: ordinal not in range(128)", (
        f'encode ascii surrogateescape behaves like strict: {e}'
    )
try:
    'héllo'.encode('ascii', 'surrogatepass')
    assert False, 'encode ascii surrogatepass of non-ascii string should error'
except UnicodeEncodeError as e:
    assert str(e) == "'ascii' codec can't encode character '\\xe9' in position 1: ordinal not in range(128)", (
        f'encode ascii surrogatepass behaves like strict: {e}'
    )

# Like CPython, an unknown error handler name is only looked up if it's actually needed.
assert 'hello'.encode('ascii', 'bogus') == b'hello'
try:
    'héllo'.encode('ascii', 'bogus')
    assert False, 'encode ascii with unknown error handler should error'
except LookupError as e:
    assert str(e) == "unknown error handler name 'bogus'", f'encode ascii unknown error handler: {e}'

try:
    'hello'.encode('not-a-real-codec')
    assert False, 'encode with unsupported codec should error'
except LookupError as e:
    assert str(e) == 'unknown encoding: not-a-real-codec', f'encode unknown encoding: {e}'

# Wrong-type encoding/errors → CPython's `_PyArg_BadArgument` named wording.
# Routed through `bad_arg_named` on `EncodeArgs`; matches CPython exactly,
# including `None`-vs-`NoneType` (lone `None` reads as `"not None"`).
for bad, expected_type in ((42, 'int'), (None, 'None'), (b'utf-8', 'bytes')):
    try:
        'hello'.encode(bad)
        assert False, f'encode({bad!r}) should error'
    except TypeError as e:
        assert str(e) == f"encode() argument 'encoding' must be str, not {expected_type}", (
            f'encode({bad!r}) wrong type: {e}'
        )
    try:
        'hello'.encode('utf-8', bad)
        assert False, f'encode(errors={bad!r}) should error'
    except TypeError as e:
        assert str(e) == f"encode() argument 'errors' must be str, not {expected_type}", (
            f'encode(errors={bad!r}) wrong type: {e}'
        )

# isidentifier()
assert 'hello'.isidentifier() == True
assert '_hello'.isidentifier() == True
assert '__init__'.isidentifier() == True
assert 'hello123'.isidentifier() == True
assert ''.isidentifier() == False
assert '123hello'.isidentifier() == False
assert 'hello world'.isidentifier() == False
assert 'hello-world'.isidentifier() == False
assert 'class'.isidentifier() == True  # isidentifier doesn't check keywords
# Full Unicode XID: accented letters and combining marks count, not just ASCII.
assert 'café'.isidentifier() == True
assert 'á'.isidentifier() == True  # base letter + combining acute accent
assert 'Ω'.isidentifier() == True
assert '3'.isidentifier() == False
assert '\u0301'.isidentifier() == False
assert 'a\u0301'.isidentifier() == True
assert '℘'.isidentifier() == True
assert '℘\u0301'.isidentifier() == True
assert '·'.isidentifier() == False
assert 'a·'.isidentifier() == True
assert '\u2118x'.isidentifier() == True

# isprintable()
assert 'Hello, World!'.isprintable() == True
assert ''.isprintable() == True
assert 'a\nb'.isprintable() == False
assert '\t'.isprintable() == False
assert '\x7f'.isprintable() == False
assert ' '.isprintable() == True
assert '\xa0'.isprintable() == False
assert '\u2028'.isprintable() == False
assert '\u200b'.isprintable() == False
assert 'é中😀'.isprintable() == True
assert '\U000e0001'.isprintable() == False
assert '\U0010ffff'.isprintable() == False

# istitle()
assert 'Hello World'.istitle() == True
assert 'Hello'.istitle() == True
assert 'HELLO'.istitle() == False
assert 'hello'.istitle() == False
assert ''.istitle() == False
assert 'Hello world'.istitle() == False
assert '123'.istitle() == False
assert 'Hello 123 World'.istitle() == True
assert "They'Re".istitle() == True
assert 'A中B'.istitle() == True
assert 'Ǆemal'.istitle() == True
assert 'ǅemal'.istitle() == True
assert 'ǆemal'.istitle() == False
assert 'Aǅ'.istitle() == False
assert 'Aǅ'.isupper() == False
assert 'aǅ'.islower() == False
assert 'ǅ'.isupper() == False
assert 'Ⓐ'.isupper() == True

# === Phase 10: Unicode support for is* methods ===

# isdecimal with Unicode decimal digits
assert '٠١٢٣٤٥٦٧٨٩'.isdecimal() == True
assert '０１２３４５６７８９'.isdecimal() == True
assert '०१२३४५६७८९'.isdecimal() == True
assert '²'.isdecimal() == False
assert '½'.isdecimal() == False

# isdigit with superscripts and subscripts
assert '²³'.isdigit() == True
assert '₀₁₂₃₄₅₆₇₈₉'.isdigit() == True
assert '0123456789'.isdigit() == True
assert '٠١٢٣٤٥٦٧٨٩'.isdigit() == True
assert '½'.isdigit() == False

# isnumeric with fractions and other numerics
assert '½'.isnumeric() == True
assert '²'.isnumeric() == True
assert '٠١٢٣٤٥٦٧٨٩'.isnumeric() == True
assert '0123456789'.isnumeric() == True

# === Phase 11: expandtabs ===

# expandtabs() default tabsize=8
assert '\thello'.expandtabs() == '        hello'
assert ''.expandtabs() == ''
assert 'no tabs here'.expandtabs() == 'no tabs here'

# expandtabs() with explicit tabsize
assert '\thello'.expandtabs(4) == '    hello'
assert '\thello'.expandtabs(8) == '        hello'
assert '\thello'.expandtabs(1) == ' hello'

# expandtabs() column tracking (tabs align to next tabstop)
assert 'a\tb'.expandtabs() == 'a       b'
assert 'ab\tcd'.expandtabs() == 'ab      cd'
assert 'abcdefg\th'.expandtabs() == 'abcdefg h'
assert 'abcdefgh\ti'.expandtabs() == 'abcdefgh        i'
assert 'a\tb\tc'.expandtabs(4) == 'a   b   c'

# expandtabs() with tabsize=0 (tabs become nothing)
assert '\thello'.expandtabs(0) == 'hello'
assert 'a\tb\tc'.expandtabs(0) == 'abc'

# expandtabs() with negative tabsize (treated as 0)
assert '\thello'.expandtabs(-1) == 'hello'
assert '\thello'.expandtabs(-(2**31)) == 'hello'

# expandtabs() takes a C int, so a tabsize outside i32 overflows rather than
# being accepted -- at every magnitude, and through __index__ too.
for bad_tabsize in (2**31, 2**63, 10**30, -(2**31) - 1):
    try:
        '\thello'.expandtabs(bad_tabsize)
        assert False, 'expected an out-of-range tabsize to overflow'
    except OverflowError as e:
        assert str(e) == 'Python int too large to convert to C int'


class BigTabsize:
    def __index__(self):
        return 2**31


try:
    '\thello'.expandtabs(BigTabsize())
    assert False, 'expected an out-of-range __index__ tabsize to overflow'
except OverflowError as e:
    assert str(e) == 'Python int too large to convert to C int'

# expandtabs() with newlines resetting column
assert 'a\tb\nc\td'.expandtabs(4) == 'a   b\nc   d'
assert '\t\n\t'.expandtabs(4) == '    \n    '
assert 'a\tb\rc\td'.expandtabs(4) == 'a   b\rc   d'

# expandtabs() with keyword argument
assert '\thello'.expandtabs(tabsize=4) == '    hello'

# expandtabs() error cases
try:
    'hello'.expandtabs(wrong=4)
    assert False, 'expandtabs wrong kwarg should raise'
except TypeError as e:
    assert str(e) == "expandtabs() got an unexpected keyword argument 'wrong'", f'wrong: {e}'

try:
    'hello'.expandtabs(4, tabsize=8)
    assert False, 'expandtabs pos + kwarg should raise'
except TypeError as e:
    assert str(e) == 'expandtabs() takes at most 1 argument (2 given)', f'dup: {e}'

try:
    'hello'.expandtabs(4, 5)
    assert False, 'expandtabs too many args should raise'
except TypeError as e:
    assert str(e) == 'expandtabs() takes at most 1 argument (2 given)', f'toomany: {e}'

# splitlines() error cases
try:
    'hello'.splitlines(wrong=True)
    assert False, 'splitlines wrong kwarg should raise'
except TypeError as e:
    assert str(e) == "splitlines() got an unexpected keyword argument 'wrong'", f'wrong: {e}'

try:
    'hello'.splitlines(True, keepends=False)
    assert False, 'splitlines pos + kwarg should raise'
except TypeError as e:
    assert str(e) == 'splitlines() takes at most 1 argument (2 given)', f'dup: {e}'


# === argument type and arity errors ===
def raises(f):
    try:
        f()
        assert False, 'expected an exception'
    except Exception as exc:
        return f'{type(exc).__name__}: {exc}'


assert raises(lambda: 'abc'.find(1)) == 'TypeError: find() argument 1 must be str, not int'
assert raises(lambda: 'abc'.rfind(b'a')) == 'TypeError: rfind() argument 1 must be str, not bytes'
assert raises(lambda: 'abc'.count(None)) == 'TypeError: count() argument 1 must be str, not None'
assert raises(lambda: 'abc'.index(1, RaisingIndex())) == 'TypeError: index() argument 1 must be str, not int'
assert raises(lambda: 'abc'.strip(1)) == 'TypeError: strip arg must be None or str'
assert raises(lambda: 'abc'.rstrip(b'a')) == 'TypeError: rstrip arg must be None or str'
assert raises(lambda: 'abc'.removeprefix(1)) == 'TypeError: removeprefix() argument must be str, not int'
assert raises(lambda: 'abc'.removesuffix(None)) == 'TypeError: removesuffix() argument must be str, not None'
assert raises(lambda: 'abc'.partition(1)) == 'TypeError: must be str, not int'
assert raises(lambda: 'abc'.rpartition(None)) == 'TypeError: must be str, not NoneType'
assert raises(lambda: 'abc'.split(1)) == 'TypeError: must be str or None, not int'
assert raises(lambda: 'abc'.rsplit(b'a')) == 'TypeError: must be str or None, not bytes'
assert raises(lambda: 'abc'.replace(1, 'a')) == 'TypeError: replace() argument 1 must be str, not int'
assert raises(lambda: 'abc'.replace('a', None)) == 'TypeError: replace() argument 2 must be str, not None'
assert raises(lambda: 'a'.center(5, 1)) == 'TypeError: The fill character must be a unicode character, not int'
assert raises(lambda: 'a'.ljust(5, 'ab')) == 'TypeError: The fill character must be exactly one character long'
assert raises(lambda: 'abc'.find()) == 'TypeError: find expected at least 1 argument, got 0'
assert raises(lambda: 'abc'.rindex('a', 1, 2, 3)) == 'TypeError: rindex expected at most 3 arguments, got 4'
assert raises(lambda: 'abc'.lstrip('a', 'b')) == 'TypeError: lstrip expected at most 1 argument, got 2'
assert raises(lambda: 'abc'.count(sub='a')) == 'TypeError: str.count() takes no keyword arguments'
assert raises(lambda: 'abc'.strip(chars='a')) == 'TypeError: str.strip() takes no keyword arguments'
assert raises(lambda: 'a b'.split(None, 1, 2)) == 'TypeError: split() takes at most 2 arguments (3 given)'
assert raises(lambda: 'a b'.rsplit(None, 1, 2)) == 'TypeError: rsplit() takes at most 2 arguments (3 given)'
assert raises(lambda: 'a b'.split(' ', 1, maxsplit=2)) == 'TypeError: split() takes at most 2 arguments (3 given)'
