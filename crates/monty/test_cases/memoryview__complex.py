class AsComplex:
    def __complex__(self):
        return 2.5 - 3j


class AsFloat:
    def __float__(self):
        return 1.25


class BadComplex:
    def __complex__(self):
        return []


for code, size, component in [('Zf', 8, 'f'), ('Zd', 16, 'd')]:
    raw = bytearray(3 * size)
    view = memoryview(raw).cast(code)
    assert view.format == code and view.itemsize == size
    assert view.shape == (3,) and view.strides == (size,)
    view[0] = 1 + 2j
    view[1] = AsComplex()
    view[2] = AsFloat()
    assert memoryview(raw).cast(component).tolist() == [1, 2, 2.5, -3, 1.25, 0]
    assert view[::-1].tolist() == [1.25, 2.5 - 3j, 1 + 2j]
    assert all(type(x) is complex for x in view)
    other = memoryview(bytearray(3 * size)).cast('@' + code)
    assert other.format == '@' + code
    other[:] = view
    assert other == view and other.tobytes() == raw
    other[1] = 3
    assert other[1] == 3 + 0j
    assert view.cast('B').cast(code, [3, 1])[0, 0] == 1 + 2j
    for invalid in [BadComplex(), '1j', None]:
        try:
            other[0] = invalid
        except TypeError as exc:
            assert str(exc) == f"memoryview: invalid type for format '{code}'"
        else:
            assert False
    assert other[0] == 1 + 2j
    view[0] = complex(float('nan'), 0)
    assert view != memoryview(view)


class ReleasingComplex:
    def __complex__(self):
        target.release()
        owner.clear()
        return 1j


owner = bytearray(16)
target = memoryview(owner).cast('Zd')
try:
    target[0] = ReleasingComplex()
except ValueError as exc:
    assert str(exc) == 'operation forbidden on released memoryview object'
else:
    assert False
assert owner == b''
