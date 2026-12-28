# /// monty
# mount-fs = true
# ///
from pathlib import Path

path = root / 'update.bin'
path.write_bytes(b'old contents')
with path.open('w+b') as f:
    assert f.read() == b''
    assert f.write(b'abcdef') == 6
    f.seek(0)
    old = f.read()
    f.seek(2)
    assert f.write(b'XY') == 2
    assert f.tell() == 4
    assert f.read() == b'ef'
    f.write(b'Z')
    f.seek(100)
    assert f.write(b'') == 0
    assert f.seek(0, 2) == 7
    f.seek(0)
    assert f.read() == b'abXYefZ'
    assert old == b'abcdef'

with open(path, 'wb') as f:
    f.write(b'abcdef')
    f.seek(2)
    f.write(b'XY')
assert path.read_bytes() == b'abXYef'

with Path(path).open('wb+') as f:
    assert f.read() == b''
    f.write(b'one\ntwo\n')
    f.seek(0)
    assert list(f) == [b'one\n', b'two\n']
    f.seek(0)
    f.write(b'ONE')
    f.seek(0)
    assert list(f) == [b'ONE\n', b'two\n']

# Each write copies the bytearray before the next mutation.
path = root / 'bytearray.bin'
data = bytearray(b'abc')
assert path.write_bytes(data) == 3
data[0] = 120
assert path.read_bytes() == b'abc'

with path.open('w+b') as f:
    assert f.write(data) == 3
    data[1] = 121
    for part in [data, bytearray(b'!'), b'?']:
        assert f.write(part) == len(part)
    assert f.tell() == 8
    f.seek(0)
    assert f.read() == b'xbcxyc!?'

# Writable files validate the argument type even after close.
try:
    f.write('text')
    assert False, 'expected TypeError'
except TypeError as exc:
    assert str(exc) == "a bytes-like object is required, not 'str'"

with path.open('w') as f:
    try:
        f.write(data)
        assert False, 'expected TypeError'
    except TypeError as exc:
        assert str(exc) == 'write() argument must be str, not bytearray'
