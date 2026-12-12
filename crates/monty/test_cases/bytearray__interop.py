import base64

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
assert table(b'a', b'b')[97] == 98
