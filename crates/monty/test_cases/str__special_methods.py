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
