make = ''.__new__
assert make is str.__new__
assert make.__self__ is str
assert make.__name__ == '__new__'
assert make.__qualname__ == 'str.__new__'
assert make(str, 42) == '42'

assert str.__new__(str) == ''
assert str.__new__(str, b'abc', encoding='ascii') == 'abc'
text = 'Å' + str(1234567890123456789)
assert str.__str__(text) is text
assert str.__repr__('a') == "'a'"
assert str.__format__('Å', '>3') == '  Å'
assert str.__len__(text) == len(text)
assert 'Å'.__len__() == 1
assert str.__hash__(text) == hash(text)
assert next(str.__iter__(text)) == 'Å'
assert str.__getitem__(text, 0) == 'Å'
assert str.__contains__(text, 'Å') is True
assert str.__eq__(text, text) is True
assert str.__eq__(text, 1) is NotImplemented
assert str.__lt__(text, 1) is NotImplemented
assert str.__lt__('a', 'b') is True
assert str.__le__('a', 'a') is True
assert str.__gt__('b', 'a') is True
assert str.__ge__('b', 'b') is True
assert str.__add__('a', 'b') == 'ab'
assert str.__mul__('a', 2) == 'aa'
assert str.__rmul__('a', 2) == 'aa'
assert str.__mod__('%s:%d', ('x', 2)) == 'x:2'

try:
    str.__add__('a', 1)
    assert False
except TypeError as exc:
    assert str(exc) == 'can only concatenate str (not "int") to str'

try:
    str.__format__('a', 1)
    assert False
except TypeError as exc:
    assert str(exc) == '__format__() argument must be str, not int'

try:
    text.__len__(1)
    assert False
except TypeError as exc:
    assert str(exc) == 'expected 0 arguments, got 1'

try:
    str.__rmul__(text, 1.5)
    assert False
except TypeError as exc:
    assert str(exc) == "'float' object cannot be interpreted as an integer"

try:
    str.__format__(text, format_spec='')
    assert False
except TypeError as exc:
    assert str(exc) == 'str.__format__() takes no keyword arguments'

try:
    str.__new__()
    assert False
except TypeError as exc:
    assert str(exc) == 'str.__new__(): not enough arguments'

try:
    str.__new__(42, [])
    assert False
except TypeError as exc:
    assert str(exc) == 'str.__new__(X): X is not a type object (int)'

try:
    str.__new__(tuple, [])
    assert False
except TypeError as exc:
    assert str(exc) == 'str.__new__(tuple): tuple is not a subtype of str'

# The matching substring crosses the scanner's 64 KiB boundary inside a multibyte character.
haystack = 'a' * 65535 + '🐍é' + 'b' * 65536
assert str.__contains__(haystack, '🐍é')
assert 'a🐍é' in haystack
assert '🐍b' not in haystack
assert '' in ''
assert 'longer' not in 'short'
