import base64
import binascii
import fnmatch
import os.path
import re

assert base64.b64encode(b'\xfb\xff', altchars=bytearray(b'-_')) == b'-_8='
assert base64.b64decode(bytearray(b'YQ==')) == b'a'
assert base64.b32decode(bytearray(b'ME======')) == b'a'
assert base64.b32hexdecode(bytearray(b'C4======')) == b'a'
assert base64.b16decode(bytearray(b'61')) == b'a'
assert base64.a85decode(bytearray(b'z')) == bytes(4)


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

for parts in [[], [b'a', b'b']]:
    try:
        sum(parts, bytearray())
    except TypeError as exc:
        assert str(exc) == "sum() can't sum bytearray [use b''.join(seq) instead]"
    else:
        assert False

assert eval(bytearray(b'40 + 2')) == 42
scope = {}
exec(bytearray(b'x = 42'), scope)
assert scope['x'] == 42

for decode in [bytearray.fromhex, bytearray().fromhex]:
    result = list(map(decode, ['61', '62']))
    assert result == [b'a', b'b']
    assert all(type(item) is bytearray for item in result)
table = bytearray.maketrans
assert table is bytearray().maketrans
assert table.__self__ is None
assert table(b'a', b'b')[97] == 98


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


for codec in [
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

for width in [2**31, -(2**63)]:
    assert data.hex(':', width) == '61626344'
    assert binascii.hexlify(data, b':', width) == b'61626344'


data = bytearray(b'abc')
match = re.search(b'(bc)', data)
assert match is not None and match.string is data
assert re.findall(b'[ab]', data) == [b'a', b'b']
assert re.sub(b'b', bytearray(b'x'), data) == b'axc'
assert type(re.sub(b'x', b'y', data)) is bytes
assert type(re.escape(data)) is bytes
data[1] = 68
assert match.group() == b'Dc'
data.clear()
assert match.span() == (1, 3)
assert match.groups() == (b'',)
assert match.group() == b''
assert "match=b''" in repr(match)
data.extend(b'xyz')
assert match.group() == b'yz'
whole = re.fullmatch(b'.+', data)
assert whole is not None and type(whole.group()) is bytes


for operation in ['basename', 'join', 'fnmatch']:
    try:
        if operation == 'basename':
            os.path.basename(bytearray(b'/a/b'))
        elif operation == 'join':
            os.path.join(bytearray(b'/a'), b'b')
        else:
            fnmatch.fnmatch(bytearray(b'abc'), b'a*')
    except TypeError:
        pass
    else:
        assert False, operation

assert os.path.basename(b'/a/b') == b'b'
assert os.path.join(b'/a', b'b') == os.path.join('/a', 'b').encode()
assert fnmatch.fnmatch(b'abc', b'a*')
