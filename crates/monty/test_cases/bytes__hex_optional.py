# Adapted from CPython's BaseBytesTest.test_hex_separator_basics.
# https://github.com/python/cpython/blob/3.14/Lib/test/test_bytes.py


class GroupSize:
    def __index__(self):
        return -2


for source in [b'', b'ab', b'abc']:
    data = bytes(list(source))
    assert data.hex(':', 0) == data.hex()
    assert data.hex(b':', 1) == ':'.join(source[i : i + 1].hex() for i in range(len(source)))
    for args in [(None,), (None, 0), (None, 2), (':', None), (b':', None)]:
        try:
            data.hex(*args)
        except TypeError:
            pass
        else:
            assert False, args
assert b'abc'.hex(':', GroupSize()) == '6162:63'
assert b'abc'.hex(bytes_per_sep=2) == '616263'
assert b'abc'.hex(sep=':', bytes_per_sep=2) == '61:6263'
try:
    b'abc'.hex(bytes_per_sep=None)
except TypeError:
    pass
else:
    assert False
