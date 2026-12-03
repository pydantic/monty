import copy
import csv
import io
import json
import sys
from io import BufferedRandom, BufferedReader, BufferedRWPair, BufferedWriter, BytesIO, TextIOWrapper


def check(exc_type, message, fn):
    try:
        fn()
    except exc_type as e:
        assert type(e) is exc_type
        assert str(e) == message
    else:
        assert False, 'did not raise'


# === TextIOWrapper: reading ===
w = TextIOWrapper(BytesIO(b'h\xc3\xa9llo\r\nworld\rx\n'), encoding='utf-8')
assert w.read() == 'héllo\nworld\nx\n'
assert w.read() == ''
assert w.newlines == ('\r', '\n', '\r\n')
assert TextIOWrapper(BytesIO(b'a\r\nb'), newline='').read() == 'a\r\nb'
w = TextIOWrapper(BytesIO(b'h\xc3\xa9llo\r\nworld'), encoding='utf-8')
assert w.read(2) == 'hé'
assert w.tell() == 3
assert w.read(3) == 'llo'
assert w.tell() == 6
assert w.read() == '\nworld'
w = TextIOWrapper(BytesIO(b'a\r\nb'))
assert [w.read(1), w.read(1), w.read(1), w.read(1)] == ['a', '\n', 'b', '']
w = TextIOWrapper(BytesIO(b'a\r\nb'))
assert w.read(2) == 'a\n'
assert w.tell() == 3
assert TextIOWrapper(BytesIO(b'abc')).read(-1) == 'abc'
assert TextIOWrapper(BytesIO(b'abc')).read(None) == 'abc'
b = BytesIO(b'abc')
w = TextIOWrapper(b, encoding='utf-8')
assert w.read(0) == ''
assert b.tell() == 0
check(TypeError, "argument should be integer or None, not 'float'", lambda: TextIOWrapper(BytesIO()).read(1.0))
check(TypeError, 'TextIOWrapper.read() takes no keyword arguments', lambda: TextIOWrapper(BytesIO()).read(size=1))

# === TextIOWrapper: lines ===
w = TextIOWrapper(BytesIO(b'a\r\nb\rc'))
assert [w.readline(), w.readline(), w.readline(), w.readline()] == ['a\n', 'b\n', 'c', '']
assert TextIOWrapper(BytesIO(b'abcdef\n')).readline(3) == 'abc'
assert TextIOWrapper(BytesIO(b'ab\ncd')).readline(-1) == 'ab\n'
assert TextIOWrapper(BytesIO(b'a\nb\nc')).readlines() == ['a\n', 'b\n', 'c']
assert TextIOWrapper(BytesIO(b'ab\ncd\nef')).readlines(3) == ['ab\n', 'cd\n']
assert list(TextIOWrapper(BytesIO(b'a\nb\nc'))) == ['a\n', 'b\n', 'c']
assert TextIOWrapper(BytesIO(b'a\r\nb\rc\n'), newline='\n').readlines() == ['a\r\n', 'b\rc\n']
assert TextIOWrapper(BytesIO(b'a\r\nb\rc\n'), newline='\r').readlines() == ['a\r', '\nb\r', 'c\n']
assert TextIOWrapper(BytesIO(b'a\r\nb\rc\n'), newline='\r\n').readlines() == ['a\r\n', 'b\rc\n']
w = TextIOWrapper(BytesIO(b'a\r\n'), newline='\n')
w.read()
assert w.newlines is None
w = TextIOWrapper(BytesIO(b'a\r\nb\r'), newline='')
assert w.read() == 'a\r\nb\r'
assert w.newlines == ('\r', '\r\n')
check(TypeError, "'float' object cannot be interpreted as an integer", lambda: TextIOWrapper(BytesIO()).readline(1.0))

# === TextIOWrapper: writing ===
# `newline='\n'` throughout: CPython's default writes `\r\n` on Windows.
b = BytesIO()
w = TextIOWrapper(b, encoding='utf-8', newline='\n')
assert w.write('h\xe9\n') == 3
assert w.tell() == 4
w.flush()
assert b.getvalue() == b'h\xc3\xa9\n'
b = BytesIO()
w = TextIOWrapper(b, newline='\r\n')
w.write('a\nb')
w.flush()
assert b.getvalue() == b'a\r\nb'
b = BytesIO()
w = TextIOWrapper(b, line_buffering=True, newline='\n')
assert w.write('a\n') == 2
assert b.getvalue() == b'a\n'
b = BytesIO()
w = TextIOWrapper(b, newline='\n')
w.writelines(['x', 'y\n'])
w.flush()
assert b.getvalue() == b'xy\n'
# a write after a read lands where the read left the buffer
b = BytesIO(b'abc')
w = TextIOWrapper(b)
assert w.read(1) == 'a'
assert w.write('X') == 1
w.flush()
assert b.getvalue() == b'abcX'
check(TypeError, 'write() argument must be str, not bytes', lambda: TextIOWrapper(BytesIO()).write(b'x'))
check(
    TypeError,
    'TextIOWrapper.write() takes exactly one argument (0 given)',
    lambda: TextIOWrapper(BytesIO()).write(),
)
check(
    UnicodeEncodeError,
    "'ascii' codec can't encode character '\\xe9' in position 0: ordinal not in range(128)",
    lambda: TextIOWrapper(BytesIO(), encoding='ascii').write('\xe9'),
)
check(
    UnicodeDecodeError,
    "'ascii' codec can't decode byte 0xe9 in position 0: ordinal not in range(128)",
    lambda: TextIOWrapper(BytesIO(b'\xe9'), encoding='ascii').read(),
)
check(
    UnicodeDecodeError,
    "'utf-8' codec can't decode byte 0xff in position 1: invalid start byte",
    lambda: TextIOWrapper(BytesIO(b'a\xff'), encoding='utf-8').read(),
)
assert TextIOWrapper(BytesIO(b'a\xff'), encoding='utf-8', errors='replace').read() == 'a�'

# === TextIOWrapper: seek, tell, truncate ===
w = TextIOWrapper(BytesIO(b'abcdef'))
assert w.read(2) == 'ab'
assert w.tell() == 2
assert w.seek(0) == 0
assert w.read(1) == 'a'
assert w.seek(0, 2) == 6
assert w.read() == ''
assert w.seek(0, 1) == 6
w = TextIOWrapper(BytesIO(b'ab\ncd'))
assert w.read() == 'ab\ncd'
assert w.tell() == 5
w = TextIOWrapper(BytesIO(b'\xc3\xa9x'), encoding='utf-8')
assert w.read(1) == 'é'
assert w.tell() == 2
check(io.UnsupportedOperation, "can't do nonzero cur-relative seeks", lambda: TextIOWrapper(BytesIO(b'ab')).seek(1, 1))
check(io.UnsupportedOperation, "can't do nonzero end-relative seeks", lambda: TextIOWrapper(BytesIO(b'ab')).seek(1, 2))
check(ValueError, 'negative seek position -1', lambda: TextIOWrapper(BytesIO(b'ab')).seek(-1))
check(ValueError, 'invalid whence (3, should be 0, 1 or 2)', lambda: TextIOWrapper(BytesIO(b'ab')).seek(0, 3))
b = BytesIO()
w = TextIOWrapper(b)
w.write('abcdef')
w.seek(2)
assert w.truncate() == 2
w.flush()
assert b.getvalue() == b'ab'
# A truncate keeps the decoded text not yet returned, whether or not it succeeds.
w = TextIOWrapper(BytesIO(b'abcdef'), encoding='utf-8')
assert w.read(1) == 'a'
check(ValueError, 'negative size value -1', lambda: w.truncate(-1))
assert w.read() == 'bcdef'
w = TextIOWrapper(BufferedRandom(BytesIO(b'abcdef')), encoding='utf-8')
assert w.read(1) == 'a'
assert w.truncate() == 6
assert w.read() == 'bcdef'

# === TextIOWrapper: attributes ===
b = BytesIO()
w = TextIOWrapper(b, encoding='ascii')
assert repr(w) == "<_io.TextIOWrapper encoding='ascii'>"
assert w.encoding == 'ascii'
assert w.errors == 'strict'
assert w.newlines is None
assert w.line_buffering is False
assert w.write_through is False
assert w.buffer is b
assert w.closed is False
assert (w.readable(), w.writable(), w.seekable(), w.isatty()) == (True, True, True, False)
assert TextIOWrapper(BytesIO(), encoding='UTF8').encoding == 'UTF8'
assert type(TextIOWrapper(BytesIO())) is io.TextIOWrapper
check(io.UnsupportedOperation, 'fileno', lambda: TextIOWrapper(BytesIO()).fileno())
check(AttributeError, "'_io.BytesIO' object has no attribute 'name'", lambda: TextIOWrapper(BytesIO()).name)
check(AttributeError, "'_io.TextIOWrapper' object has no attribute 'mode'", lambda: TextIOWrapper(BytesIO()).mode)

# === TextIOWrapper: construction errors ===
check(TypeError, "TextIOWrapper() missing required argument 'buffer' (pos 1)", lambda: TextIOWrapper())
check(
    TypeError,
    'TextIOWrapper() takes at most 6 arguments (7 given)',
    lambda: TextIOWrapper(BytesIO(), 'utf-8', None, None, False, False, 1),
)
check(LookupError, 'unknown encoding: nope', lambda: TextIOWrapper(BytesIO(), encoding='nope'))
check(
    TypeError,
    "TextIOWrapper() argument 'encoding' must be str or None, not int",
    lambda: TextIOWrapper(BytesIO(), encoding=1),
)
check(
    TypeError,
    "TextIOWrapper() argument 'errors' must be str or None, not int",
    lambda: TextIOWrapper(BytesIO(), errors=1),
)
check(
    TypeError,
    "TextIOWrapper() argument 'newline' must be str or None, not int",
    lambda: TextIOWrapper(BytesIO(), newline=1),
)
check(ValueError, 'illegal newline value: x', lambda: TextIOWrapper(BytesIO(), newline='x'))
check(AttributeError, "'int' object has no attribute 'readable'", lambda: TextIOWrapper(1))
w = TextIOWrapper(
    buffer=BytesIO(b'x'), encoding='utf-8', errors=None, newline=None, line_buffering=False, write_through=False
)
assert w.read() == 'x'


# === TextIOWrapper: what the buffer's read() returns ===
class NoneBuffer:
    closed = False
    name = 'f.txt'

    def readable(self):
        return True

    def writable(self):
        return True

    def seekable(self):
        return True

    def tell(self):
        return 0

    def flush(self):
        pass

    def close(self):
        pass

    def read(self, size=-1):
        return None

    def read1(self, size=-1):
        return None


assert repr(TextIOWrapper(NoneBuffer(), encoding='utf-8')) == "<_io.TextIOWrapper name='f.txt' encoding='utf-8'>"
check(BlockingIOError, 'Read returned None.', lambda: TextIOWrapper(NoneBuffer(), encoding='utf-8').read())
check(AttributeError, "'_io.TextIOWrapper' object has no attribute 'nope'", lambda: TextIOWrapper(BytesIO()).nope())


# === TextIOWrapper: capabilities of the buffer ===
class NoAccess:
    closed = False

    def readable(self):
        return False

    def writable(self):
        return False

    def seekable(self):
        return False

    def flush(self):
        pass

    def close(self):
        pass


check(io.UnsupportedOperation, 'not readable', lambda: TextIOWrapper(NoAccess()).read())
check(io.UnsupportedOperation, 'not writable', lambda: TextIOWrapper(NoAccess()).write('x'))
check(io.UnsupportedOperation, 'underlying stream is not seekable', lambda: TextIOWrapper(NoAccess()).tell())
check(io.UnsupportedOperation, 'underlying stream is not seekable', lambda: TextIOWrapper(NoAccess()).seek(0))


class Raw:
    closed = False

    def __init__(self):
        self.data = b'abc\ndef'
        self.pos = 0

    def readable(self):
        return True

    def writable(self):
        return False

    def seekable(self):
        return False

    def read(self, n=-1):
        r = self.data[self.pos :] if n < 0 else self.data[self.pos : self.pos + n]
        self.pos += len(r)
        return r

    def read1(self, n=-1):
        return self.read(n)

    def flush(self):
        pass

    def close(self):
        self.closed = True


assert TextIOWrapper(Raw()).read() == 'abc\ndef'
assert TextIOWrapper(Raw()).readline() == 'abc\n'

# === TextIOWrapper: closing and detaching ===
b = BytesIO(b'x')
w = TextIOWrapper(b)
assert w.close() is None
assert w.closed is True
assert b.closed is True
assert w.close() is None
closed = TextIOWrapper(BytesIO(b'x'), encoding='UTF-8')
closed.close()
check(ValueError, 'I/O operation on closed file.', lambda: closed.read())
check(ValueError, 'I/O operation on closed file.', lambda: closed.write('x'))
check(ValueError, 'I/O operation on closed file.', lambda: closed.tell())
check(ValueError, 'I/O operation on closed file.', lambda: closed.flush())
check(ValueError, 'I/O operation on closed file.', lambda: closed.readable())
check(ValueError, 'I/O operation on closed file.', lambda: next(closed))
assert repr(closed) == "<_io.TextIOWrapper encoding='UTF-8'>"
b = BytesIO(b'x')
w = TextIOWrapper(b, encoding='UTF-8')
assert w.detach() is b
check(ValueError, 'underlying buffer has been detached', lambda: w.read())
check(ValueError, 'underlying buffer has been detached', lambda: w.closed)
assert repr(w) == "<_io.TextIOWrapper encoding='UTF-8'>"
with TextIOWrapper(BytesIO(b'ctx')) as w:
    assert w.read() == 'ctx'
assert w.closed

# === BufferedReader ===
r = BufferedReader(BytesIO(b'abcdef'))
assert r.read(2) == b'ab'
assert r.peek(1)[:1] == b'c'
assert r.read1(1) == b'c'
assert r.read() == b'def'
assert r.tell() == 6
r = BufferedReader(BytesIO(b'a\nb\nc'))
assert r.readline() == b'a\n'
assert r.readlines() == [b'b\n', b'c']
assert list(BufferedReader(BytesIO(b'a\nb'))) == [b'a\n', b'b']
assert BufferedReader(BytesIO(b'abc')).read1(-1) == b'abc'
assert BufferedReader(BytesIO(b'abc')).peek() == b'abc'
r = BufferedReader(BytesIO(b'abc'))
assert r.read(1) == b'a'
assert r.seek(0) == 0
assert r.read() == b'abc'
assert r.seek(-1, 2) == 2
assert r.read() == b'c'
assert r.seek(1, 1) == 4
r = BufferedReader(BytesIO(b'abc'))
assert repr(r) == '<_io.BufferedReader>'
assert type(r.raw) is BytesIO
assert (r.closed, r.readable(), r.writable(), r.seekable(), r.isatty()) == (False, True, False, True, False)
assert BufferedReader(raw=BytesIO(b'x'), buffer_size=4).read() == b'x'
check(io.UnsupportedOperation, 'write', lambda: BufferedReader(BytesIO()).write(b'x'))
check(io.UnsupportedOperation, 'truncate', lambda: BufferedReader(BytesIO()).truncate())
check(ValueError, 'read length must be non-negative or -1', lambda: BufferedReader(BytesIO(b'abc')).read(-2))
check(TypeError, "argument should be integer or None, not 'float'", lambda: BufferedReader(BytesIO()).read(1.0))
check(ValueError, 'negative seek value -1', lambda: BufferedReader(BytesIO(b'abc')).seek(-1))
r = BufferedReader(BytesIO(b'abc'))
r.peek(1)
# a relative seek is moved back over the bytes `peek()` holds, which must not overflow
check(OverflowError, 'new position too large', lambda: r.seek(-(2**63), 1))
# A seek the raw stream refuses keeps the bytes `peek()` holds.
r = BufferedReader(BytesIO(b'abcdef'))
assert r.peek(1)[:1] == b'a'
check(ValueError, 'negative seek value -1', lambda: r.seek(-1))
assert r.read() == b'abcdef'
check(ValueError, 'whence value 5 unsupported', lambda: BufferedReader(BytesIO(b'abc')).seek(0, 5))
check(ValueError, 'whence value -1 unsupported', lambda: BufferedRandom(BytesIO(b'abc')).seek(0, -1))
# `SEEK_DATA` (3) reaches the raw stream, except on Windows, which has no such constant.
if sys.platform != 'win32':
    check(ValueError, 'invalid whence (3, should be 0, 1 or 2)', lambda: BufferedReader(BytesIO(b'abc')).seek(0, 3))
check(io.UnsupportedOperation, 'fileno', lambda: BufferedReader(BytesIO()).fileno())
check(AttributeError, "'_io.BytesIO' object has no attribute 'name'", lambda: BufferedReader(BytesIO()).name)
check(TypeError, "BufferedReader() missing required argument 'raw' (pos 1)", lambda: BufferedReader())
check(TypeError, 'BufferedReader() takes at most 2 arguments (3 given)', lambda: BufferedReader(BytesIO(), 10, 1))
check(ValueError, 'buffer size must be strictly positive', lambda: BufferedReader(BytesIO(), 0))
check(TypeError, "'str' object cannot be interpreted as an integer", lambda: BufferedReader(BytesIO(), 'x'))
check(AttributeError, "'int' object has no attribute 'readable'", lambda: BufferedReader(1))
check(io.UnsupportedOperation, 'File or stream is not readable.', lambda: BufferedReader(NoAccess()))
check(io.UnsupportedOperation, 'File or stream is not writable.', lambda: BufferedWriter(NoAccess()))
check(io.UnsupportedOperation, 'File or stream is not seekable.', lambda: BufferedRandom(NoAccess()))

# === BufferedWriter and BufferedRandom ===
b = BytesIO()
x = BufferedWriter(b)
assert x.write(b'abc') == 3
assert x.tell() == 3
x.flush()
assert b.getvalue() == b'abc'
check(io.UnsupportedOperation, 'read', lambda: BufferedWriter(BytesIO()).read())
check(io.UnsupportedOperation, 'read1', lambda: BufferedWriter(BytesIO()).read1())
check(io.UnsupportedOperation, 'read', lambda: BufferedWriter(BytesIO()).readline())
check(AttributeError, "'_io.BufferedWriter' object has no attribute 'peek'", lambda: BufferedWriter(BytesIO()).peek())
check(TypeError, "a bytes-like object is required, not 'str'", lambda: BufferedWriter(BytesIO()).write('x'))
assert BufferedWriter(BytesIO(b'abc')).truncate() == 0
assert (BufferedWriter(BytesIO()).readable(), BufferedReader(BytesIO()).writable()) == (False, False)
b = BytesIO(b'hello')
x = BufferedRandom(b)
assert x.read(2) == b'he'
assert x.write(b'XY') == 2
assert x.tell() == 4
x.flush()
assert b.getvalue() == b'heXYo'
x.seek(0)
assert x.read() == b'heXYo'
b = BytesIO()
x = BufferedRandom(b)
x.write(b'abcdef')
assert x.truncate(2) == 2
assert b.getvalue() == b'ab'
# A truncate first moves the raw stream back over the bytes held for `peek()`.
x = BufferedRandom(BytesIO(b'abcdef'))
x.peek(1)
assert x.read(1) == b'a'
assert x.truncate(3) == 3
assert x.tell() == 1
assert x.read() == b'bc'
# Many short lines read from one held chunk.
lines = BufferedReader(BytesIO(b'ab\n' * 3000)).readlines()
assert (len(lines), lines[0], lines[-1]) == (3000, b'ab\n', b'ab\n')
r = BufferedReader(BytesIO(b'abcdef'))
assert r.peek(1)[:1] == b'a'
assert (r.read(1), r.read(2), r.peek(1)[:1], r.read()) == (b'a', b'bc', b'd', b'def')

# === buffered reads past the held bytes ===
r = BufferedReader(BytesIO(b'abcdef'))
assert r.peek(1)[:1] == b'a'
assert r.read(2) == b'ab'
assert r.read(10) == b'cdef'
assert r.read(1) == b''
assert BufferedReader(BytesIO(b'ab')).read1(0) == b''
r = BufferedReader(BytesIO(b'hello\nworld\n'))
assert r.readline(3) == b'hel'
assert r.readline(10) == b'lo\n'
assert r.readline(2) == b'wo'
assert BufferedReader(BytesIO(b'a\nbb\nccc\n')).readlines(2) == [b'a\n', b'bb\n']
# A one-byte buffer reads a long line in many chunks.
assert len(BufferedReader(BytesIO(b'x' * 5000 + b'\nz'), 1).readline()) == 5001

# === buffered writelines ===
b = BytesIO()
w = BufferedWriter(b)
assert w.writelines([b'a', b'bc']) is None
w.flush()
assert b.getvalue() == b'abc'
check(TypeError, "a bytes-like object is required, not 'str'", lambda: BufferedWriter(BytesIO()).writelines(['x']))
check(io.UnsupportedOperation, 'write', lambda: BufferedReader(BytesIO()).writelines([b'x']))
w = BufferedWriter(BytesIO())
w.close()
check(ValueError, 'I/O operation on closed file.', lambda: w.writelines([b'x']))
check(
    TypeError, '_IOBase.writelines() takes no keyword arguments', lambda: BufferedWriter(BytesIO()).writelines(lines=[])
)
check(
    TypeError, '_IOBase.writelines() takes no keyword arguments', lambda: TextIOWrapper(BytesIO()).writelines(lines=[])
)

# === BufferedRandom: a write after a peek lands at the read position ===
b = BytesIO(b'abcdef')
r = BufferedRandom(b)
assert r.peek(1)[:1] == b'a'
assert r.read(1) == b'a'
assert r.write(b'XY') == 2
r.flush()
assert b.getvalue() == b'aXYdef'
assert r.tell() == 3


# === buffered: what the raw stream reports ===
class NamedRaw:
    closed = False
    name = 'f.bin'
    mode = 'rb'

    def readable(self):
        return True

    def writable(self):
        return True

    def seekable(self):
        return True

    def read(self, size=-1):
        return b''

    def tell(self):
        return -1

    def flush(self):
        pass

    def close(self):
        pass


r = BufferedReader(NamedRaw())
assert (r.name, r.mode) == ('f.bin', 'rb')
assert repr(r) == "<_io.BufferedReader name='f.bin'>"
check(OSError, 'Raw stream returned invalid position -1', lambda: r.tell())
# TextIOWrapper passes a negative buffer position through unchecked
assert TextIOWrapper(NamedRaw()).tell() == -1
check(AttributeError, "'_io.BufferedReader' object has no attribute 'nope'", lambda: r.nope())
r = BufferedReader(BytesIO())
assert hash(r) == hash(r)
assert bool(r)
r.close()
check(ValueError, 'I/O operation on closed file.', lambda: iter(r))

# === BufferedRWPair ===
a, b = BytesIO(b'in'), BytesIO()
p = BufferedRWPair(a, b)
assert p.read() == b'in'
assert p.write(b'out') == 3
p.flush()
assert b.getvalue() == b'out'
assert (p.readable(), p.writable(), p.seekable(), p.closed) == (True, True, False, False)
assert p.close() is None
assert (a.closed, b.closed) == (True, True)
# The reader stays usable after the writer is closed directly, and `close()` still closes it.
a, b = BytesIO(b'xyz'), BytesIO()
p = BufferedRWPair(a, b)
b.close()
assert p.closed is True
assert p.read(1) == b'x'
assert p.peek(1)[:1] == b'y'
assert p.readline() == b'yz'
assert p.close() is None
assert a.closed is True
check(ValueError, 'read of closed file', lambda: p.read(1))
a, b = BytesIO(b'xyz'), BytesIO()
p = BufferedRWPair(a, b)
a.close()
check(ValueError, 'read of closed file', lambda: p.read(1))
assert p.write(b'w') == 1


# A pair still closes its reader when closing its writer fails.
class FailingClose:
    closed = False

    def writable(self):
        return True

    def flush(self):
        pass

    def close(self):
        self.closed = True
        raise OSError('writer close')


a = BytesIO()
check(OSError, 'writer close', lambda: BufferedRWPair(a, FailingClose()).close())
assert a.closed is True
check(io.UnsupportedOperation, 'seek', lambda: BufferedRWPair(BytesIO(), BytesIO()).seek(0))
check(io.UnsupportedOperation, 'seek', lambda: BufferedRWPair(BytesIO(), BytesIO()).tell())
check(io.UnsupportedOperation, 'detach', lambda: BufferedRWPair(BytesIO(), BytesIO()).detach())
check(
    AttributeError,
    "'_io.BufferedRWPair' object has no attribute 'raw'",
    lambda: BufferedRWPair(BytesIO(), BytesIO()).raw,
)
check(TypeError, 'BufferedRWPair expected at least 2 arguments, got 1', lambda: BufferedRWPair(BytesIO()))
check(
    TypeError, 'BufferedRWPair() takes no keyword arguments', lambda: BufferedRWPair(reader=BytesIO(), writer=BytesIO())
)


# === buffered closing and detaching ===
def closed_reader():
    r = BufferedReader(BytesIO(b'abc'))
    r.close()
    return r


def closed_writer():
    x = BufferedWriter(BytesIO(b'abc'))
    x.close()
    return x


b = BytesIO(b'x')
r = BufferedReader(b)
r.close()
assert (r.closed, b.closed) == (True, True)
check(ValueError, 'read of closed file', lambda: closed_reader().read())
check(ValueError, 'read of closed file', lambda: closed_reader().read1())
check(ValueError, 'peek of closed file', lambda: closed_reader().peek())
check(ValueError, 'readline of closed file', lambda: closed_reader().readline())
check(ValueError, 'I/O operation on closed file.', lambda: closed_reader().readlines())
check(ValueError, 'seek of closed file', lambda: closed_reader().seek(0))
check(ValueError, 'truncate of closed file', lambda: closed_reader().truncate())
check(ValueError, 'I/O operation on closed file.', lambda: closed_reader().flush())
check(ValueError, 'I/O operation on closed file.', lambda: closed_reader().tell())
check(ValueError, 'write to closed file', lambda: closed_writer().write(b'x'))
check(ValueError, 'flush of closed file', lambda: closed_writer().flush())
check(ValueError, 'flush of closed file', lambda: closed_writer().detach())
check(io.UnsupportedOperation, 'write', lambda: closed_reader().write(b'x'))
assert closed_reader().writable() is False
assert closed_reader().close() is None
b = BytesIO(b'x')
r = BufferedReader(b)
assert r.detach() is b
check(ValueError, 'raw stream has been detached', lambda: r.read())
assert repr(r) == '<_io.BufferedReader>'
with BufferedReader(BytesIO(b'ctx')) as r:
    assert r.read() == b'ctx'
assert r.closed

# === wrappers layered on each other ===
b = BytesIO()
w = TextIOWrapper(BufferedWriter(b), encoding='utf-8', newline='\n')
w.write('layered ☃\n')
w.flush()
assert b.getvalue() == 'layered ☃\n'.encode()
assert TextIOWrapper(BufferedReader(BytesIO(b'one\ntwo\n'))).readlines() == ['one\n', 'two\n']

# === methods as values and through the class ===
w = TextIOWrapper(BytesIO(b'a\nb\n'), encoding='utf-8')
readline = w.readline
assert readline() == 'a\n'
assert TextIOWrapper.readline(w) == 'b\n'
r = BufferedReader(BytesIO(b'xyz'))
read = r.read
assert read(1) == b'x'
assert BufferedReader.read(r, 1) == b'y'
d = io.IncrementalNewlineDecoder(None, True)
decode = d.decode
assert decode('a\r\nb') == 'a\nb'
assert io.IncrementalNewlineDecoder.decode(d, 'x\r') == 'x'
assert d.getstate() == (b'', 1)
d.reset()
assert io.IncrementalNewlineDecoder.getstate(d) == (b'', 0)
check(
    TypeError,
    "descriptor 'read' for '_io.TextIOWrapper' objects doesn't apply to a '_io.StringIO' object",
    lambda: TextIOWrapper.read(io.StringIO('x')),
)

# === wrappers as file arguments ===
b = BytesIO()
w = TextIOWrapper(b, encoding='utf-8', newline='\n')
json.dump({'a': 1}, w)
print('hi', file=w)
csv.writer(w).writerow(['x', 'y'])
w.flush()
assert b.getvalue() == b'{"a": 1}hi\nx,y\r\n'
assert json.load(TextIOWrapper(BytesIO(b'[1, 2]'))) == [1, 2]
assert list(csv.reader(TextIOWrapper(BytesIO(b'a,b\n1,2\n')))) == [['a', 'b'], ['1', '2']]
check(TypeError, "a bytes-like object is required, not 'str'", lambda: json.dump([1], BufferedWriter(BytesIO())))


# === a name leading back to its wrapper ===
class LoopNamedRaw:
    closed = True

    def readable(self):
        return True

    def seekable(self):
        return False

    def writable(self):
        return True


raw = LoopNamedRaw()
r = BufferedReader(raw)
raw.name = r
check(RuntimeError, 'reentrant call inside _io.BufferedReader.__repr__', lambda: repr(r))
raw.name = [r]
check(RuntimeError, 'reentrant call inside _io.BufferedReader.__repr__', lambda: repr(r))
raw = LoopNamedRaw()
t = TextIOWrapper(raw, encoding='utf-8')
raw.name = t
check(RuntimeError, 'reentrant call inside _io.TextIOWrapper.__repr__', lambda: repr(t))


# A `name` raising `AttributeError` or `ValueError` is left out; anything else propagates.
class FailingName(LoopNamedRaw):
    error = ValueError

    @property
    def name(self):
        raise self.error('no name')


raw = FailingName()
r = BufferedReader(raw)
assert repr(r) == '<_io.BufferedReader>'
raw.error = TypeError
check(TypeError, 'no name', lambda: repr(r))

# === copying ===
check(TypeError, "cannot pickle 'TextIOWrapper' instances", lambda: copy.copy(TextIOWrapper(BytesIO())))
check(TypeError, "cannot pickle 'BufferedReader' instances", lambda: copy.deepcopy(BufferedReader(BytesIO())))
check(TypeError, "cannot pickle '_io.BufferedRWPair' object", lambda: copy.copy(BufferedRWPair(BytesIO(), BytesIO())))
check(
    TypeError,
    "cannot pickle '_io.IncrementalNewlineDecoder' object",
    lambda: copy.copy(io.IncrementalNewlineDecoder(None, True)),
)

# === IncrementalNewlineDecoder ===
D = io.IncrementalNewlineDecoder
assert repr(D) == "<class '_io.IncrementalNewlineDecoder'>"
d = D(None, True)
assert d.decode('a\r') == 'a'
assert d.decode('\nb') == '\nb'
assert d.decode('c\r') == 'c'
assert d.getstate() == (b'', 1)
assert d.newlines == '\r\n'
assert d.decode('', final=True) == '\n'
assert d.newlines == ('\r', '\r\n')
d = D(None, False)
assert d.decode('a\r') == 'a'
assert d.decode('\nb\r\r\n') == '\r\nb\r\r\n'
assert d.newlines == ('\r', '\r\n')
assert d.getstate() == (b'', 0)
assert D(None, True).decode('x\r', True) == 'x\n'
assert D(decoder=None, translate=True, errors='x').decode(input='a', final=True) == 'a'
assert D(None, 2).decode('a\r\n') == 'a\n'
d = D(None, True)
d.setstate((b'', 1))
assert d.decode('x') == '\nx'
assert d.getstate() == (b'', 0)
# The flag is masked to its low bit, whatever its size.
d.setstate((b'', 2**100 + 1))
assert d.getstate() == (b'', 1)
d = D(None, True)
d.decode('a\r\n')
assert d.reset() is None
assert d.newlines is None
check(TypeError, "decoder should return a string result, not 'bytes'", lambda: D(None, True).decode(b'x'))
check(TypeError, "decoder should return a string result, not 'int'", lambda: D(None, True).decode(1))
check(TypeError, 'setstate(): illegal state argument', lambda: D(None, True).setstate((b'', 'x')))
check(TypeError, 'setstate(): illegal state argument', lambda: D(None, True).setstate((b'',)))
check(TypeError, 'state argument must be a tuple', lambda: D(None, True).setstate(1))
check(TypeError, "IncrementalNewlineDecoder() missing required argument 'decoder' (pos 1)", lambda: D())
check(TypeError, "IncrementalNewlineDecoder() missing required argument 'translate' (pos 2)", lambda: D(None))
check(TypeError, 'IncrementalNewlineDecoder() takes at most 3 arguments (4 given)', lambda: D(None, True, 'strict', 1))
check(TypeError, "decode() missing required argument 'input' (pos 1)", lambda: D(None, True).decode())
check(
    AttributeError,
    "'_io.IncrementalNewlineDecoder' object has no attribute 'nope'",
    lambda: D(None, True).nope(),
)

# === Monty-only refusals ===
# Monty supports fewer codecs and no wrapped decoders; CPython accepts both.
if sys.platform == 'monty':
    check(
        NotImplementedError,
        'TextIOWrapper does not support the utf-16 encoding; only UTF-8 and ASCII',
        lambda: TextIOWrapper(BytesIO(), encoding='utf-16'),
    )
    check(
        NotImplementedError,
        'IncrementalNewlineDecoder only supports decoder=None, since Monty has no codecs module',
        lambda: D(1, True),
    )
    # Monty reads with `read()` where CPython uses `read1()` here.
    check(
        TypeError,
        "underlying read() should have returned a bytes-like object, not 'NoneType'",
        lambda: TextIOWrapper(NoneBuffer(), encoding='utf-8').readline(),
    )
    # The sandbox is POSIX, so the default `newline` writes `\n` on every host.
    b = BytesIO()
    w = TextIOWrapper(b)
    w.write('a\n')
    assert b.getvalue() == b'a\n'
    # The sandbox's locale encoding is UTF-8; CPython's depends on the host.
    assert TextIOWrapper(BytesIO()).encoding == 'UTF-8'
    assert repr(TextIOWrapper(BytesIO())) == "<_io.TextIOWrapper encoding='UTF-8'>"
    # Each layer of wrapping holds a native re-entry level, so deep nesting is refused.
    nested = BytesIO()
    try:
        for _ in range(20):
            nested = BufferedReader(nested)
        assert False, 'expected RecursionError'
    except RecursionError:
        pass

    # A raw `read()` that drains the reader it feeds leaves `readline()` consistent.
    class Reentrant:
        closed = False
        reads = 0

        def readable(self):
            return True

        def read(self, size=-1):
            self.reads += 1
            if self.reads == 1:
                return b'aaaa'
            if self.reads == 2:
                drained.read1(4)
                return b'x'
            return b''

    drained = BufferedReader(Reentrant(), 4)
    assert drained.readline() == b'x'

    # A long chain of wrappers linked through `name` is refused rather than overflowing.
    chain = None
    for _ in range(100):
        link = LoopNamedRaw()
        link.name = chain
        chain = BufferedReader(link)
    try:
        repr(chain)
        assert False, 'expected RecursionError'
    except RecursionError:
        pass
