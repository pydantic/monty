data = bytearray(b'a')
append = getattr(data, 'append')
append(98)
bytearray.extend(data, b'c')
assert data == b'abc'
assert append.__name__ == 'append' and append.__self__ is data
assert list(map(data.count, [97, 98, 120])) == [1, 1, 0]
assert getattr(data, 'upper')() == b'ABC'
try:
    bytearray.append([], 1)
except TypeError:
    pass
else:
    assert False
assert data.extend('') is None
assert data == b'abc'
