import binascii


class Grow:
    def __index__(self):
        data.append(68)
        return 2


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
