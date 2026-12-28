import base64
import binascii


class Release:
    def __index__(self):
        view.release()
        owner.clear()
        return 1

    def __bool__(self):
        with view:
            pass
        return False


owner = bytearray(b'abc')
for operation, message in [
    (lambda: b'abc'.replace(view, b'x', Release()), 'memoryview has 1 exported buffer'),
    (lambda: b'abc'.replace(view, view, Release()), 'memoryview has 2 exported buffers'),
    (lambda: binascii.crc32(view, Release()), 'memoryview has 1 exported buffer'),
    (lambda: binascii.a2b_base64(view, strict_mode=Release()), 'memoryview has 1 exported buffer'),
    (lambda: binascii.a2b_qp(view, header=Release()), 'memoryview has 1 exported buffer'),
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
            binascii.crc32(view, Release())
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


# Direct binascii calls borrow the live buffer. The base64 wrapper copies it.
class Mutate:
    def __bool__(self):
        view[0] = 90
        return False


view = memoryview(bytearray(b'YWJj'))
assert binascii.a2b_base64(view, strict_mode=Mutate()) == b'ebc'
view = memoryview(b'Y.W.J.j.')[::2]
assert base64.standard_b64decode(view) == b'abc'
assert base64.b64decode(view, validate=Release()) == b'abc'
