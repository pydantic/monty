calls = []
response = 0


class Coordinate:
    def __init__(self, axis):
        self.axis = axis

    def __index__(self):
        calls.append(self.axis)
        return response


def access(key, write):
    if write:
        view[key] = 1
    else:
        return view[key]


view = memoryview(bytearray(b'abc'))
assert view[-1,] == 99
assert view[True] == 98
view[False,] = 65
assert view[0] == 65

for write in [False, True]:
    response = -1
    calls.clear()
    result = access((Coordinate(0),), write)
    assert calls == [0]
    if write:
        assert view[-1] == 1
    else:
        assert result == 99

    # Reject invalid keys before converting any coordinates.
    for key, kind, message in [
        ((), NotImplementedError, 'sub-views are not implemented'),
        ((Coordinate(0),) * 65, TypeError, 'cannot index 1-dimension view with 65-element tuple'),
        ((Coordinate(0), None), TypeError, 'memoryview: invalid slice key'),
        ((slice(None), 0), TypeError, 'memoryview: invalid slice key'),
        ('x', TypeError, 'memoryview: invalid slice key'),
        ((3,), IndexError, 'index out of bounds on dimension 1'),
        (-4, IndexError, 'index out of bounds on dimension 1'),
        (
            (slice(None),),
            NotImplementedError,
            'memoryview slice assignments are currently restricted to ndim = 1'
            if write
            else 'multi-dimensional slicing is not implemented',
        ),
    ]:
        calls.clear()
        try:
            access(key, write)
        except Exception as exc:
            assert isinstance(exc, kind)
            assert str(exc) == message
        else:
            assert False, key
        assert calls == []

for write in [False, True]:
    calls.clear()
    response = 2**100
    one = memoryview(bytearray(8))
    try:
        if write:
            one[Coordinate(0)] = 1
        else:
            one[Coordinate(0)]
    except IndexError as exc:
        assert str(exc) == "cannot fit 'Coordinate' into an index-sized integer"
    else:
        assert False
    assert calls == [0]
