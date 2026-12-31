import re

# template replacement returns the result and the number of replacements
assert re.subn(r'\d+', 'X', 'a1b22c') == ('aXbXc', 2)
assert re.subn(r'z', 'X', 'abc') == ('abc', 0)
assert re.subn(r'', '-', 'ab') == ('-a-b-', 3)
assert re.subn(r'a', 'b', 'aaaa', count=2) == ('bbaa', 2)
assert re.subn(r'a', 'b', 'aaaa', count=-1) == ('aaaa', 0)
assert re.subn(r'(\w)(\w)', r'\2\1', 'abcd') == ('badc', 2)
assert re.subn(rb'a', b'b', b'banana') == (b'bbnbnb', 3)
assert re.subn(r'A', 'b', 'aaa', flags=re.IGNORECASE) == ('bbb', 3)
# a match replaced by itself still counts
assert re.subn(r'a', 'a', 'aa') == ('aa', 2)

# callable replacement
assert re.subn(r'\d+', lambda m: str(int(m[0]) * 2), 'a1b22c') == ('a2b44c', 2)
assert re.subn(r'\d', lambda m: None, 'a1b2') == ('ab', 2)
assert re.subn(r'z', lambda m: 'X', 'abc') == ('abc', 0)

# compiled pattern
pattern = re.compile(r'\s+')
assert pattern.subn(' ', 'a   b \n c') == ('a b c', 2)
assert pattern.subn(repl='', string='a b c', count=1) == ('ab c', 1)
assert pattern.subn(lambda m: '_', 'a b') == ('a_b', 1)

try:
    re.subn('a')
    raise AssertionError('expected TypeError')
except TypeError as exc:
    assert str(exc) == "subn() missing 2 required positional arguments: 'repl' and 'string'"
