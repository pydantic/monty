def expect_error(function, kind, message):
    try:
        function()
    except Exception as exc:
        assert isinstance(exc, kind)
        assert str(exc) == message, (str(exc), message)
    else:
        assert False


expect_error(lambda: memoryview(obj=b'a'), TypeError, "memoryview() missing required argument 'object' (pos 1)")
expect_error(lambda: memoryview(b'a').tobytes(1), TypeError, "tobytes() argument 'order' must be str or None, not int")
expect_error(lambda: int(memoryview(b'xyz')), ValueError, "invalid literal for int() with base 10: b'xyz'")
expect_error(lambda: int(memoryview(b'123'), 10), TypeError, "int() can't convert non-string with explicit base")
released = memoryview(b'123')
released.release()
strided = memoryview(b'123')[::2]
expect_error(lambda: int.from_bytes(released), ValueError, 'operation forbidden on released memoryview object')
expect_error(lambda: int.from_bytes(strided), BufferError, 'memoryview: underlying buffer is not C-contiguous')
for invalid in [released, strided]:
    expect_error(
        lambda: int(invalid),
        TypeError,
        "int() argument must be a string, a bytes-like object or a real number, not 'memoryview'",
    )

# Search bounds are converted before dimensional lookup is checked.
for shape in [[], [1], [1, 1]]:
    view = memoryview(b'x').cast('B', shape)
    for bound in [None, 1.5]:
        try:
            view.index(0, bound)
        except TypeError as exc:
            assert str(exc) == 'slice indices must be integers or have an __index__ method'
        else:
            assert False

try:
    0 in memoryview(b'x').cast('B', [])
except TypeError as exc:
    assert str(exc) == "argument of type 'memoryview' is not a container or iterable"
else:
    assert False

released = memoryview(b'x')
released.release()
try:
    released.index(0, None)
except TypeError as exc:
    assert str(exc) == 'slice indices must be integers or have an __index__ method'
else:
    assert False

for wrong in [None, 1, 'x', [], {}]:
    try:
        memoryview(bytearray(1))[:] = wrong
    except TypeError as exc:
        assert str(exc) == f"a bytes-like object is required, not '{type(wrong).__name__}'"
    else:
        assert False

for size in range(3):
    for consumed in range(size + 1):
        view = memoryview(bytes(size))
        iterator = iter(view)
        for _ in range(consumed):
            next(iterator)
        view.release()
        try:
            next(iterator)
        except StopIteration:
            assert consumed == size
        except ValueError as exc:
            assert consumed < size
            assert str(exc) == 'operation forbidden on released memoryview object'
        else:
            assert False

# === Invalid owners, hashing and byte order ===
expect_error(lambda: memoryview(123), TypeError, "memoryview: a bytes-like object is required, not 'int'")
view = memoryview(bytearray(b'abc'))
expect_error(lambda: hash(view), ValueError, 'cannot hash writable memoryview object')
expect_error(lambda: hash(view.toreadonly()), TypeError, "unhashable type: 'bytearray'")
expect_error(lambda: view.tobytes('Q'), ValueError, "order must be 'C', 'F' or 'A'")
expect_error(lambda: view.tobytes('C\0'), ValueError, 'embedded null character')
view.release()
expect_error(lambda: 97 in view, ValueError, 'operation forbidden on released memoryview object')


# === Failed scalar conversions leave the buffer intact ===
class BadIndex:
    def __index__(self):
        return []


class RaisingIndex:
    def __init__(self, kind):
        self.kind = kind

    def __index__(self):
        raise self.kind('custom index')


def assign(value):
    view[0] = value


owner = bytearray(b'x')
view = memoryview(owner)
for value in [None, 1.5, 'x', b'x', bytearray(b'x'), memoryview(b'x'), [], BadIndex(), RaisingIndex(TypeError)]:
    expect_error(lambda: assign(value), TypeError, "memoryview: invalid type for format 'B'")
for value in [-1, 256, 2**100, RaisingIndex(ValueError), RaisingIndex(OverflowError)]:
    expect_error(lambda: assign(value), ValueError, "memoryview: invalid value for format 'B'")
expect_error(lambda: assign(RaisingIndex(RuntimeError)), RuntimeError, 'custom index')
assert owner == b'x'
view[0] = True
assert owner == b'\x01'
view.release()
owner.clear()
