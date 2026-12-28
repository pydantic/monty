class Release:
    def __index__(self):
        view.release()
        owner.clear()
        return 1


owner = bytearray(b'abc')
for operation, message in [
    (lambda: b'abc'.replace(view, b'x', Release()), 'memoryview has 1 exported buffer'),
    (lambda: b'abc'.replace(view, view, Release()), 'memoryview has 2 exported buffers'),
]:
    view = memoryview(owner)
    try:
        operation()
    except BufferError as exc:
        assert str(exc) == message
    else:
        assert False
    assert view.tobytes() == owner == b'abc'
    view.release()


class Nested:
    def __index__(self):
        sibling.release()
        try:
            b'abc'.replace(view, b'x', Release())
        except BufferError as exc:
            assert str(exc) == 'memoryview has 2 exported buffers'
        else:
            assert False
        view[0] = 90
        return 1


view = memoryview(owner)
sibling = view[:]
assert b'Zbc'.replace(view, b'x', Nested()) == b'x'
view.release()
owner.clear()
