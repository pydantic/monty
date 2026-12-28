def error(kind, method, *args, **kwargs):
    try:
        method(*args, **kwargs)
    except kind as exc:
        assert type(exc) is kind
        return str(exc)
    else:
        assert False, (method, args, kwargs)


# Shared implementations should name the receiver that was actually called.
for factory in [bytes, bytearray]:
    data = factory(b'abc')
    prefix = factory.__name__
    for name in ['join', 'partition', 'rpartition', 'removeprefix', 'removesuffix', 'zfill', 'fromhex']:
        method = getattr(data, name)
        for args in [(), (1, 2, 3, 4)]:
            assert (
                error(TypeError, method, *args) == f'{prefix}.{name}() takes exactly one argument ({len(args)} given)'
            )
        assert error(TypeError, method, surprise=1) == f'{prefix}.{name}() takes no keyword arguments'

    for name in ['strip', 'lstrip', 'rstrip', 'center', 'ljust', 'rjust', 'find', 'count', 'startswith', 'endswith']:
        method = getattr(data, name)
        assert error(TypeError, method, surprise=1) == f'{prefix}.{name}() takes no keyword arguments'
        error(TypeError, method, 1, 2, 3, 4)

    assert error(TypeError, factory.maketrans, surprise=1) == f'{prefix}.maketrans() takes no keyword arguments'
    for name in ['strip', 'lstrip', 'rstrip']:
        method = getattr(data, name)
        assert error(TypeError, method, 1, 2) == f'{name} expected at most 1 argument, got 2'
    assert error(TypeError, data.center) == 'center expected at least 1 argument, got 0'
    assert error(TypeError, data.center, 4, None) == 'center() argument 2 must be a byte string of length 1, not None'

    # Width conversion precedes fill validation, even when no padding is needed.
    for pad in [data.center, data.ljust, data.rjust]:
        error(TypeError, pad)
        error(TypeError, pad, 1, b'')
        assert error(TypeError, pad, 'x', 32) == "'str' object cannot be interpreted as an integer"
        unchanged = pad(2)
        assert unchanged == data
        assert type(unchanged) is factory
        if factory is bytearray:
            assert unchanged is not data

for value in [None, 1.2]:
    assert error(TypeError, bytearray, value) == f"cannot convert '{type(value).__name__}' object to bytearray"

# Other invalid calls must still raise the right exception.
data = bytearray(b'abc')
for method in [data.lower, data.isalpha, data.clear, data.copy]:
    error(TypeError, method, 1)
    error(TypeError, method, 1, 2, 3, 4)
    error(TypeError, method, surprise=1)
for method in [data.append, data.extend, data.remove, data.insert, data.resize]:
    error(TypeError, method)
    error(TypeError, method, 1, 2, 3, 4)
    error(TypeError, method, surprise=1)
for method in [
    data.pop,
    data.split,
    data.splitlines,
    data.replace,
    data.hex,
    data.decode,
    data.expandtabs,
    data.translate,
]:
    error(TypeError, method, 1, 2, 3, 4)
    error(TypeError, method, surprise=1)
for method in [data.extend, data.insert, data.join, data.strip, data.removeprefix, data.split, data.replace]:
    error(TypeError, method, 1)
for method in [data.startswith, data.endswith]:
    error(TypeError, method)
    error(TypeError, method, 1)
for method in [data.find, data.index, data.count]:
    error(TypeError, method)
    for value in ['a', 1.2, None]:
        error(TypeError, method, value)
    error(ValueError, method, 10**100)
for fill in [b'ab', b'', bytearray(b'xx'), 1, 'x', True, [], 1.2]:
    error(TypeError, data.center, 4, fill)

error(TypeError, data.append, None)
error(TypeError, data.decode, None)
error(TypeError, data.decode, 1)
for sep in [None, 1, [1], bytearray(b':')]:
    error(TypeError, data.hex, sep)
for sep in [b'xx', 'é', 'éa', []]:
    error(ValueError, data.hex, sep)
error(TypeError, data.hex, None, 'x')
error(TypeError, data.hex, bytes_per_sep='x')
error(TypeError, data.join, [b'a', 1])
error(TypeError, data.removeprefix, None)
error(TypeError, data.replace)
error(TypeError, data.replace, b'a', 1)
error(TypeError, data.split, maxsplit='x')
error(TypeError, data.startswith, (b'z', 1))
error(TypeError, data.startswith, (1,), 100)
error(TypeError, data.startswith, None)
error(TypeError, data.translate)
error(TypeError, data.translate, 1)
error(TypeError, data.translate, None, delete=None)
error(TypeError, bytearray.maketrans)
error(TypeError, bytearray.maketrans, 1)
error(TypeError, bytearray.maketrans, 1, 2, 3, 4)
error(TypeError, bytearray.fromhex, 1)
error(TypeError, bytearray, unknown=1)
error(TypeError, bytearray, 1, 'x')
error(TypeError, bytearray, 'x')
error(TypeError, bytearray, b'x', 'x')
error(TypeError, bytearray, 'x', encoding=None)
error(TypeError, bytearray, 1, 2, 3, 4)
error(ValueError, bytearray, -1)
error(ValueError, data.find, 256)
error(ValueError, data.remove, 1)

assert data.startswith((b'a', 1))
assert data.endswith((b'c', 1))
assert data.find(97) == 0
assert data.hex(sep=':') == '61:62:63'
