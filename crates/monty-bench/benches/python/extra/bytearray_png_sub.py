# Undo the PNG Sub filter on 8-bit grayscale scanlines. Each byte after the
# first is the difference from the preceding reconstructed pixel, modulo 256.


def undo_sub(row):
    for x in range(1, len(row)):
        row[x] = (row[x] + row[x - 1]) & 255


# A diagonal gradient wraps from white to black at a different column in each row.
rows = [bytearray([y]) + b'\x01' * 255 for y in range(128)]
for row in rows:
    undo_sub(row)

ramp = bytes(range(256)) * 2
for y, row in enumerate(rows):
    assert row == ramp[y : y + 256]
