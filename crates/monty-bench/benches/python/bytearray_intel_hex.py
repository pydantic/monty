# Export a firmware image as Intel HEX with 32 data bytes per record.
# The length, address, record type, payload and checksum sum to zero modulo 256.


def intel_hex(image):
    lines = []
    for address in range(0, len(image), 32):
        data = image[address : address + 32]
        record = bytearray([len(data), address >> 8, address & 255, 0])
        record.extend(data)
        record.append(-sum(record) & 255)
        lines.append(':' + record.hex().upper())
    lines.append(':00000001FF')
    return '\n'.join(lines) + '\n'


output = intel_hex(bytes(range(256)) * 128 + b'Monty')
assert len(output) == 77_858
assert output.startswith(':20000000000102030405060708090A0B0C0D0E0F101112131415161718191A1B1C1D1E1FF0\n')
assert output.endswith(':058000004D6F6E747964\n:00000001FF\n')
