import re

# === match ===
p = re.compile(b'\xff|(\x80\xff)', re.MULTILINE)
assert p.search(b'\n\xff').span() == (1, 2)
assert p.match(b'\n\xff') is None
m = re.match(p, b'\x80\xff\n')
assert m.span() == (0, 2)
assert m.groups() == (b'\x80\xff',)

# === Mutable subjects and immutable results ===
data = bytearray(b'abc')
match = re.search(b'(bc)', data)
assert match is not None and match.string is data
assert re.findall(b'[ab]', data) == [b'a', b'b']
assert re.sub(b'b', bytearray(b'x'), data) == b'axc'
unchanged = [
    re.sub(b'x', b'y', data),
    re.sub(b'x', lambda _: b'y', data),
    re.sub(b'a', b'z', data, count=-1),
    re.compile(b'a').sub(lambda _: b'z', data, count=-1),
    re.escape(data),
    re.fullmatch(b'.+', data).group(),
]
data[1] = 68
assert all(type(result) is bytes and result == b'abc' for result in unchanged)
assert match.group() == b'Dc'
data.clear()
assert match.span() == (1, 3)
assert match.groups() == (b'',)
assert match.group() == b''
assert "match=b''" in repr(match)
data.extend(b'xyz')
assert match.group() == b'yz'

# === findall ===
# Plain bytes cases from CPython Lib/test/test_re.py::ReTests.test_re_findall.
subject = b'a:b::c:::d'
assert re.findall(b':+', subject) == [b':', b'::', b':::']
assert re.findall(b'(:+)', subject) == [b':', b'::', b':::']
assert re.findall(b'(:)(:*)', subject) == [(b':', b''), (b':', b':'), (b':', b'::')]
assert re.compile(b'(:)(:*)').findall(subject) == [(b':', b''), (b':', b':'), (b':', b'::')]
assert re.findall(b'(x)?(\xff)', b'\xffx\xff') == [(b'', b'\xff'), (b'x', b'\xff')]
assert re.findall(b'x*', b'abxd') == [b'', b'', b'x', b'', b'']

# === split ===
# Plain bytes cases from CPython Lib/test/test_re.py::ReTests.test_re_split.
subject = b':a:b::c'
assert re.split(b':', subject) == [b'', b'a', b'b', b'', b'c']
assert re.split(b':+', subject) == [b'', b'a', b'b', b'c']
assert re.split(b'(:+)', subject) == [b'', b':', b'a', b':', b'b', b'::', b'c']
assert re.compile(b'(:+)').split(subject, maxsplit=2) == [b'', b':', b'a', b':', b'b::c']
assert re.split(b':', subject, maxsplit=-1) == [subject]
assert re.split(b'(b)|(:+)', subject) == [b'', None, b':', b'a', None, b':', b'', b'b', None, b'', None, b'::', b'c']
assert re.split(b'', b'\xff\xc3\xa9') == [b'', b'\xff', b'\xc3', b'\xa9', b'']

# === finditer ===
subject = b'\xc3\xa9 \x80!'
pattern = re.compile(b'(?P<byte>[^ !])(!)?')
for matches in (re.finditer(pattern, subject), pattern.finditer(subject)):
    found = list(matches)
    assert [m.span() for m in found] == [(0, 1), (1, 2), (3, 5)]
    assert [m.groupdict() for m in found] == [{'byte': b'\xc3'}, {'byte': b'\xa9'}, {'byte': b'\x80'}]
    assert [m.groups() for m in found] == [(b'\xc3', None), (b'\xa9', None), (b'\x80', b'!')]
    assert [m.string for m in found] == [subject] * 3
    assert found[2].span(2) == (4, 5)

# After an empty match, a non-empty alternative can still match at the same byte offset.
for _ in range(2):
    assert [m.span() for m in re.finditer(b'|.', b'\xff\x80')] == [(0, 0), (0, 1), (1, 1), (1, 2), (2, 2)]
assert [m.span() for m in re.finditer(rb'\b|\w+', b'a::bc')] == [(0, 0), (0, 1), (1, 1), (3, 3), (3, 5), (5, 5)]

# === sub ===
# Plain bytes cases from CPython Lib/test/test_re.py::ReTests.test_basic_re_sub,
# test_symbolic_refs, and test_bug_6509.
assert re.sub(b'y', b'a', b'xyz') == b'xaz'
assert re.sub(b'(?P<a1>x)', rb'\g<a1>', b'xx') == b'xx'
assert re.compile(rb'a(\w)').sub(b'b\\1', b'ac') == b'bc'
assert re.compile(b'a(.)').sub(b'b\\1', b'a\xcd') == b'b\xcd'
assert re.sub(b'(x)?(\xff)', rb'$\1-\2\377\n\\', b'\xffx\xff') == b'$-\xff\xff\n\\$x-\xff\xff\n\\'
assert re.sub(b'((((((((((x))))))))))', rb'\10a', b'x') == b'xa'
assert re.sub(b'(a)', rb'\g<0>', b'a', count=-1) == b'a'
assert re.sub(b'x*', b'_', b'abxd') == b'_a_b__d_'
assert re.compile(b'x').sub(b'\xff', b'xxx', count=2) == b'\xff\xffx'

# Template errors are raised even when there are no matches or count is negative.
for repl, message in [
    (rb'\400', 'octal escape value \\400 outside of range 0-0o377 at position 0'),
    (rb'\11', 'invalid group reference 11 at position 1'),
    (rb'\g<2>', 'invalid group reference 2 at position 3'),
    (b'\\g<\xc2\xb5>', "bad character in group name '\\xc2\\xb5' at position 3"),
    (rb'\g<a', 'missing >, unterminated name at position 3'),
    (rb'\q', 'bad escape \\q at position 0'),
    (b'\\', 'bad escape (end of pattern) at position 0'),
]:
    for count in (0, -1):
        try:
            re.sub(b'(?P<a>x)', repl, b'yy', count=count)
            assert False, 'expected PatternError'
        except re.PatternError as exc:
            assert str(exc) == message

try:
    re.compile(b'(?P<a>x)').sub(rb'\g<ab>', b'xx')
    assert False, 'expected IndexError'
except IndexError as exc:
    assert str(exc) == "unknown group name 'ab'"

# Mixed replacements fail only when used. A mixed template can fail before the final join.
assert re.sub(b'a', 'x', b'b') == b'b'
assert re.sub(b'a', 'x', b'a', count=-1) == b'a'
try:
    re.sub(b'a', 'x', b'ba')
    assert False, 'expected TypeError for mixed replacement'
except TypeError as exc:
    assert str(exc) == 'sequence item 1: expected a bytes-like object, str found'
# A literal keeps its type. Parsing escapes produces a bytes template.
for template, name in [(bytearray(b'x'), 'bytearray'), (bytearray(rb'\n'), 'bytes')]:
    try:
        re.sub('a', template, 'ba')
        assert False, 'expected TypeError for mixed replacement'
    except TypeError as exc:
        assert str(exc) == f'sequence item 1: expected str instance, {name} found'
for pattern, template, index in [
    (b'a', r'\g<0>', 1),
    (b'(x)?(a)', r'\1\2', 1),
    (b'(x)?(a)', r'\1-\2', 2),
]:
    try:
        re.sub(pattern, template, b'a')
        assert False, 'expected TypeError for mixed template'
    except TypeError as exc:
        assert str(exc) == f'sequence item {index}: expected str instance, bytes found'

# === escape ===
# From CPython Lib/test/test_re.py::ReTests.test_re_escape_bytes and test_re_escape_non_ascii_bytes.
all_bytes = bytes(range(256))
for i in all_bytes:
    char = bytes([i])
    escaped = re.escape(char)
    assert re.match(escaped, char).group() == char
    assert re.match(b'[' + escaped + b']', char).group() == char
    assert re.match(b'(?x)' + escaped, char).group() == char
assert re.match(re.escape(all_bytes), all_bytes).group() == all_bytes
for i in b'-.]{}':
    assert re.escape(bytes([i]))[:1] == b'\\'
literal_chars = b'abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789!"%\',/:;<=>@_`'
assert re.escape(literal_chars) == literal_chars
subject = 'y☠y☠y'.encode('utf-8')
escaped = re.escape(subject)
assert escaped == subject
assert re.match(escaped, subject).group() == subject
assert len(re.findall(re.escape('☠'.encode('utf-8')), subject)) == 2
