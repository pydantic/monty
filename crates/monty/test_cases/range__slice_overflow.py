# Slicing a range whose computed start/stop/step exceeds i64 produces an
# arbitrary-precision range, matching CPython.
sliced = range(0, 2**63 - 1, 2)[:: 2**63 - 1]
assert sliced.start == 0
assert sliced.stop == 2**63
assert sliced.step == 2 * (2**63 - 1)
assert repr(sliced) == 'range(0, 9223372036854775808, 18446744073709551614)'
assert list(sliced) == [0]
assert len(sliced) == 1
