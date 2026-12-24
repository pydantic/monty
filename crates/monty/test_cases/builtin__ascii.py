# === ascii(obj, /) ===

# Pure ASCII strings and primitives
assert ascii('') == "''"
assert ascii('hello') == "'hello'"
assert ascii(42) == '42'
assert ascii(True) == 'True'
assert ascii(None) == 'None'
assert ascii(b'caf\xc3\xa9') == "b'caf\\xc3\\xa9'"
assert repr(ascii) == '<built-in function ascii>'
assert ascii(ascii) == '<built-in function ascii>'

# Non-ASCII escapes: \xNN (<= 0xff), \uNNNN (<= 0xffff), \UNNNNNNNN (> 0xffff)
assert ascii('café') == "'caf\\xe9'"
assert ascii('\x00\x7f\x80\xff') == "'\\x00\\x7f\\x80\\xff'"
assert ascii('\u0100\u1234\uffff') == "'\\u0100\\u1234\\uffff'"
assert ascii('\U00010000\U0001f40d\U0010ffff') == "'\\U00010000\\U0001f40d\\U0010ffff'"

# Containers with non-ASCII elements
assert ascii(['café', '🐍', 1]) == "['caf\\xe9', '\\U0001f40d', 1]"
assert ascii(('ñ', '日本')) == "('\\xf1', '\\u65e5\\u672c')"
assert ascii({'k': 'ñ'}) == "{'k': '\\xf1'}"


# Custom class with __repr__ returning non-ASCII
class Custom:
    def __repr__(self):
        return 'Custom<λ, 🚀>'


assert ascii(Custom()) == 'Custom<\\u03bb, \\U0001f680>'


# Custom class with __repr__ returning non-string
class BadRepr:
    def __repr__(self):
        return 1


try:
    ascii(BadRepr())
    assert False, 'expected TypeError'
except TypeError as e:
    assert str(e) == 'BadRepr.__repr__() must return a str, not int'

# === Error cases ===
try:
    ascii()
    assert False, 'expected TypeError'
except TypeError as e:
    assert str(e) == 'ascii() takes exactly one argument (0 given)'

try:
    ascii(1, 2)
    assert False, 'expected TypeError'
except TypeError as e:
    assert str(e) == 'ascii() takes exactly one argument (2 given)'

try:
    ascii(obj='a')
    assert False, 'expected TypeError'
except TypeError as e:
    assert str(e) == 'ascii() takes no keyword arguments'
