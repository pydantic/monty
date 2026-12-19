import base64
import binascii


class IgnoredCharacters:
    def __contains__(self, value):
        encoded.clear()
        return value == ord(' ')


encoded = bytearray(b' z')
try:
    base64.a85decode(encoded, ignorechars=IgnoredCharacters())
except TypeError:
    pass
else:
    assert False
assert base64.a85decode(encoded, ignorechars=bytearray(b' ')) == bytes(4)

encoded = bytearray(b'YQ==')
try:
    base64.b64decode(encoded, validate=NotImplemented)
except TypeError:
    pass
else:
    assert False
encoded.clear()


class Casefold:
    def __bool__(self):
        encoded[:] = b'MI======'
        return False


encoded = bytearray(b'ME======')
assert base64.b32decode(encoded, casefold=Casefold()) == b'b'
encoded[:] = b'ME======'
assert base64.b32decode(encoded, casefold=Casefold(), map01=b'I') == b'a'


class Rewrite:
    def __bool__(self):
        data[:] = b'ZGVm'
        return False


# URL-safe decoding translates the input before testing padded. Encoding reads the live buffer.
data = bytearray(b'YWJj')
assert base64.urlsafe_b64decode(data, padded=Rewrite()) == b'abc'
assert data == b'ZGVm'
data[:] = b'YWJj'
assert base64.urlsafe_b64encode(data, padded=Rewrite()) == b'WkdWbQ'
data.clear()


class Grow:
    def __bool__(self):
        data.append(68)
        return False

    def __index__(self):
        data.append(68)
        return 2


# validate sees the live input unless altchars translation already made a copy.
data = bytearray(b'YWJj')
assert base64.b64decode(data, validate=Rewrite()) == b'def'
data[:] = b'-_8='
assert base64.b64decode(data, altchars=b'-_', validate=Grow()) == b'\xfb\xff'
assert data == b'-_8=D'

for codec in [
    lambda: base64.b64decode(data, validate=Grow()),
    lambda: binascii.a2b_base64(data, strict_mode=Grow()),
    lambda: binascii.b2a_base64(data, newline=Grow()),
    lambda: base64.urlsafe_b64encode(data, padded=Grow()),
    lambda: base64.b85encode(data, pad=Grow()),
    lambda: base64.a85encode(data, pad=Grow()),
    lambda: base64.a85encode(data, wrapcol=Grow()),
    lambda: base64.a85decode(data, foldspaces=Grow()),
]:
    data = bytearray(b'a')
    try:
        codec()
        assert False, 'expected BufferError'
    except BufferError as exc:
        assert str(exc) == 'Existing exports of data: object cannot be re-sized'
    data.append(68)
    assert data == b'aD'

for fn in [binascii.crc32, binascii.crc_hqx, binascii.hexlify, binascii.b2a_hex]:
    data = bytearray(b'abc')
    try:
        if fn in (binascii.crc32, binascii.crc_hqx):
            fn(data, Grow())
        else:
            fn(data, b':', Grow())
    except BufferError:
        pass
    else:
        assert False
    data.append(68)
    assert data == b'abcD'
