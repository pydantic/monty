assert str(OSError(2, 'nope')) == '[Errno 2] nope'
assert str(FileNotFoundError(2, 'nope')) == '[Errno 2] nope'
assert str(PermissionError(13, 'denied', 'a.txt')) == "[Errno 13] denied: 'a.txt'"
assert str(OSError(2, 'nope', None)) == '[Errno 2] nope'
assert f'{OSError(2, "nope")}' == '[Errno 2] nope'
assert str(OSError('only')) == 'only'
assert str(OSError()) == ''
assert str(ValueError(2, 'nope')) == "(2, 'nope')"

try:
    raise PermissionError(13, 'denied')
except OSError as e:
    assert str(e) == '[Errno 13] denied'
