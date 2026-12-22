import string

assert string.ascii_letters == string.ascii_lowercase + string.ascii_uppercase
assert string.printable == string.digits + string.ascii_letters + string.punctuation + string.whitespace
assert string.hexdigits == '0123456789abcdefABCDEF'
assert string.octdigits == '01234567'
assert string.capwords('  mOnTY\tPYTHON\n') == 'Monty Python'
assert string.capwords('-mOnTY--PYTHON-', '-') == '-Monty--Python-'
