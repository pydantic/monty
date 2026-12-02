# Tests for the re (regular expression) module - Match object

import re

# === Match .string attribute ===
subject = 'say ' + 'hello'  # concatenate so it isn't interned
m = re.search('hello', subject)
assert m is not None
assert m.string == 'say hello'
assert m.string is subject

# === Match truthiness ===
m = re.search(r'\d+', '123')
assert m

# === Match repr ===
m = re.search(r'\d+', 'abc 42 def')
assert repr(m) == "<re.Match object; span=(4, 6), match='42'>"

# === Object basic ===
assert bool(re.search(r'\w+', 'hello'))
assert isinstance(re.search(r'\w+', 'hello'), re.Match)
assert str(type(re.search(r'\w+', 'hello'))) == "<class 're.Match'>"

# === Match equality - Match objects are not comparable ===
m1 = re.search(r'\w+', 'hello')
m2 = re.search(r'\w+', 'hello')
assert (m1 == m2) == False
assert m1 != m2

# === Match methods are reusable on same object ===
m = re.search(r'(\w+)@(\w+)', 'user@host')
assert m is not None
assert m.group(0) == 'user@host'
assert m.group(0) == 'user@host'
assert m.group(1) == 'user'
assert m.start(1) == 0
assert m.end(1) == 4
assert m.span(0) == (0, 9)

# === .string attribute is accessible multiple times ===
m = re.search(r'hello', 'say hello world')
assert m is not None
assert m.string == 'say hello world'
assert m.string == 'say hello world'

# === Match object with empty string ===
m = re.search(r'', 'hello')
assert m is not None
assert m.string == 'hello'
assert m.group(0) == ''

# === Match object from match() function ===
m = re.match(r'(\w+)', 'hello world')
assert m is not None
assert m.group(0) == 'hello'
assert m.start(0) == 0
assert m.string == 'hello world'

# === Match object from fullmatch() function ===
m = re.fullmatch(r'\w+', 'hello')
assert m is not None
assert m.group(0) == 'hello'
assert m.start(0) == 0
assert m.end(0) == 5

# === Match repr basic format ===
m = re.search(r'\d+', 'abc 42 def')
assert repr(m) == "<re.Match object; span=(4, 6), match='42'>"

m = re.search(r'\w+', 'hello')
assert repr(m) == "<re.Match object; span=(0, 5), match='hello'>"

m = re.search(r'', 'hello')
assert repr(m) == "<re.Match object; span=(0, 0), match=''>"

# === Match repr with special characters ===
p = re.compile(r'a.b', re.DOTALL)
m = p.search('a\nb')
assert m is not None
r = repr(m)
assert r == "<re.Match object; span=(0, 3), match='a\\nb'>"

m = re.search(r'a.b', 'a\tb')
assert m is not None
r = repr(m)
assert r == "<re.Match object; span=(0, 3), match='a\\tb'>"

# backslash in matched text
m = re.search(r'a.b', 'a\\b')
assert m is not None
r = repr(m)
assert r == "<re.Match object; span=(0, 3), match='a\\\\b'>"

# carriage return in matched text
p = re.compile(r'a.b', re.DOTALL)
m = p.search('a\rb')
assert m is not None
r = repr(m)
assert r == "<re.Match object; span=(0, 3), match='a\\rb'>"

# single quote in matched text — repr switches to double quotes
m = re.search(r'a.b', "a'b")
assert m is not None
r = repr(m)
assert r == '<re.Match object; span=(0, 3), match="a\'b">'

# double quote in matched text — repr uses single quotes
m = re.search(r'a.b', 'a"b')
assert m is not None
r = repr(m)
assert r == "<re.Match object; span=(0, 3), match='a\"b'>"

# === Pattern repr ===
p = re.compile('hello')
assert repr(p) == "re.compile('hello')"

p = re.compile(r'\n\t')
assert repr(p) == "re.compile('\\\\n\\\\t')"

# === Bool as group index ===
m = re.search(r'(\w+)\s+(\w+)', 'hello world')
assert m is not None
assert m.group(True) == 'hello'
assert m.group(False) == 'hello world'
assert m.start(True) == 0
assert m.end(True) == 5
assert m.span(True) == (0, 5)
assert m.span(False) == (0, 11)

# === m[N] subscript access ===
m = re.search(r'(\w+)\s+(\w+)', 'hello world')
assert m is not None
assert m[0] == 'hello world'
assert m[1] == 'hello'
assert m[2] == 'world'

# subscript with named groups
m = re.search(r'(?P<first>\w+)\s+(?P<second>\w+)', 'hello world')
assert m is not None
assert m['first'] == 'hello'
assert m['second'] == 'world'
assert m[1] == 'hello'

# subscript with invalid index
try:
    m[99]
    assert False, 'out-of-range subscript should raise IndexError'
except IndexError as e:
    assert str(e) == 'no such group'

# === Non-ASCII subjects: positions are character offsets, not bytes ===
subject = 'héllo wörld date: 2026-07-06 ünd'
m = re.search(r'\d{4}-\d{2}-\d{2}', subject)
assert m is not None
assert m.span() == (18, 28)
assert m.start() == 18
assert m.end() == 28
assert m.span() == (18, 28)
assert subject[m.start() : m.end()] == '2026-07-06'

# group spans and unmatched groups on a non-ASCII subject
m = re.search(r'(\w+)@(\w+)(!)?', 'çontact: müller@pydantic é')
assert m is not None
assert m.span() == (9, 24)
assert m.span(1) == (9, 15)
assert m.span(2) == (16, 24)
assert m.span(3) == (-1, -1)
assert m.start(2) == 16
assert m.end(2) == 24
assert repr(m) == "<re.Match object; span=(9, 24), match='müller@pydantic'>"

# === Pattern.search / match / fullmatch with pos and endpos ===
p = re.compile(r'(?<=a)b|^c')
assert p.match('ab', 1).span() == (1, 2)
assert p.match('cab', 1) is None
assert p.search('cab', 1).span() == (2, 3)
assert p.search('cab', -5).span() == (0, 1)
assert p.search('ab', 10) is None
assert p.search('ab', 2, 1) is None
assert p.search('ab', 0, -1) is None
assert p.search(string='abab', pos=1).span() == (1, 2)
assert p.search('ab', True).span() == (1, 2)
assert p.fullmatch('abc', 1, 2).span() == (1, 2)
assert re.compile('a$').search('aab', 0, 2).span() == (1, 2)
assert re.compile('b$').search('abc', endpos=2).span() == (1, 2)
assert re.compile('^b', re.M).search('a\nb', 1).span() == (2, 3)
assert re.compile(r'\Ab').search('ab', 1) is None
assert re.compile(r'\b\w').search('ab', 1) is None
assert re.compile('é').search('ééé', 1).span() == (1, 2)
assert re.compile('(?<=é)b').match('ébé', 1).span() == (1, 2)
assert re.compile('x*').match('ab', 2).span() == (2, 2)
assert re.compile('').search('ab', 1, 1).span() == (1, 1)
assert re.compile('').search('ab', 2, 1) is None
assert re.compile('a|ab').match('xab', 1).group() == 'a'
assert re.compile('a|ab').fullmatch('xab', 1).group() == 'ab'
assert re.compile('a|ab').fullmatch('xabc', 1, 3).group() == 'ab'
assert re.compile(r'(a)\1').match('xaa', pos=1).group() == 'aa'
assert re.compile('b', re.I).match('aBc', endpos=2, pos=1).group() == 'B'
assert re.compile('abc # comment', re.X).fullmatch('xabc', 1).span() == (1, 4)

# === pos and endpos argument errors ===
try:
    p.search()
    assert False, 'expected TypeError'
except TypeError as e:
    assert str(e) == "search() missing required argument 'string' (pos 1)"
try:
    p.match('x', 1, 2, 3)
    assert False, 'expected TypeError'
except TypeError as e:
    assert str(e) == 'match() takes at most 3 arguments (4 given)'
try:
    p.fullmatch('x', bogus=1)
    assert False, 'expected TypeError'
except TypeError as e:
    assert str(e) == "fullmatch() got an unexpected keyword argument 'bogus'"
try:
    p.search('x', 1, pos=1)
    assert False, 'expected TypeError'
except TypeError as e:
    assert str(e) == "argument for search() given by name ('pos') and position (2)"
try:
    p.search('x', 1.5)
    assert False, 'expected TypeError'
except TypeError as e:
    assert str(e) == "'float' object cannot be interpreted as an integer"
try:
    p.match('x', endpos=None)
    assert False, 'expected TypeError'
except TypeError as e:
    assert str(e) == "'NoneType' object cannot be interpreted as an integer"
try:
    p.search('ab', 2**70)
    assert False, 'expected OverflowError'
except OverflowError as e:
    assert str(e) == 'Python int too large to convert to C ssize_t'
