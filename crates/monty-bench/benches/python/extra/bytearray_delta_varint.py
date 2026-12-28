# Compress a sensor trace with signed 32-bit deltas. ZigZag maps small changes of either
# sign to small unsigned integers, then each varint stores seven bits per byte.


def encode_deltas(samples):
    encoded = bytearray()
    previous = 0
    for sample in samples:
        delta = sample - previous
        previous = sample
        value = (delta << 1) ^ (delta >> 31)
        while value >= 128:
            encoded.append((value & 127) | 128)
            value >>= 7
        encoded.append(value)
    return bytes(encoded)


# Each period returns to zero and includes one-, two- and three-byte encodings.
period = [20, 21, 20, 212, 0, 16384, 0]
expected = bytes.fromhex('28 02 01 80 03 a7 03 80 80 02 ff ff 01')
encoded = encode_deltas(period * 1024)
assert encoded == expected * 1024
