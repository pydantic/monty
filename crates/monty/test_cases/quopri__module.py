# /// monty
# mount-fs = true
# ///
# quopri is vendored from CPython's own source; see crates/monty/stdlib/
import io
import quopri
import quopri as again
import sys
from quopri import decode, decodestring, encode, encodestring

is_monty = sys.platform == 'monty'

# === Module identity and metadata ===
assert quopri is again
assert quopri.__name__ == 'quopri'
assert quopri.__all__ == ['encode', 'decode', 'encodestring', 'decodestring']
assert (quopri.encode, quopri.decode) == (encode, decode)
assert (quopri.encodestring, quopri.decodestring) == (encodestring, decodestring)
if is_monty:
    assert quopri.__file__ == '<stdlib>/quopri.py'

ns = {}
exec('from quopri import *', ns)
assert sorted(k for k in ns if k != '__builtins__') == ['decode', 'decodestring', 'encode', 'encodestring']

# quopri uses binascii's codec when it can import it
assert quopri.b2a_qp is not None
assert quopri.a2b_qp is not None

# === Native binascii path, then quopri's own Python implementation ===
native = (quopri.b2a_qp, quopri.a2b_qp)
for use_native in [True, False]:
    if use_native:
        quopri.b2a_qp, quopri.a2b_qp = native
    else:
        quopri.b2a_qp, quopri.a2b_qp = None, None

    # encodestring
    assert encodestring(b'') == b''
    assert encodestring(b'plain text') == b'plain text'
    assert encodestring(b'caf\xc3\xa9') == b'caf=C3=A9'
    assert encodestring(b'a=b') == b'a=3Db'
    assert encodestring(b'\x00\x7f') == b'=00=7F'
    assert encodestring(b'trailing \nspace\t\n') == b'trailing=20\nspace=09\n'
    assert encodestring(b'a b\tc', quotetabs=True) == b'a=20b=09c'
    assert encodestring(b'a b', header=True) == b'a_b'
    assert encodestring(b'a_b=c', header=True) == b'a=5Fb=3Dc'
    # quotetabs takes precedence over header's `_` for spaces
    assert encodestring(b'a b', quotetabs=True, header=True) == b'a=20b'
    assert encodestring(b'.\nfrom here\n') == b'=2E\nfrom here\n'
    assert encodestring(b'x' * 80) == b'x' * 75 + b'=\n' + b'x' * 5

    # decodestring
    assert decodestring(b'') == b''
    assert decodestring(b'caf=C3=A9') == b'caf\xc3\xa9'
    assert decodestring(b'caf=c3=a9') == b'caf\xc3\xa9'
    assert decodestring(b'soft=\nbreak') == b'softbreak'
    assert decodestring(b'soft=\r\nbreak') == b'softbreak'
    assert decodestring(b'kept =XY and =4') == b'kept =XY and =4'
    # binascii and quopri's Python fallback disagree on CRLF and a trailing `=`
    if use_native:
        assert decodestring(b'line one\r\nline two') == b'line one\r\nline two'
        assert decodestring(b'ends with =') == b'ends with '
    else:
        assert decodestring(b'line one\r\nline two') == b'line one\nline two'
        assert decodestring(b'ends with =') == b'ends with ='
    assert decodestring(b'a_b=5F', header=True) == b'a b_'
    assert decodestring(b'a_b') == b'a_b'

    # round trips
    for data in [b'', b'\x00\x01\xfe\xff', b'a b \t\n' * 30, b'=' * 100]:
        assert decodestring(encodestring(data)) == data
        assert decodestring(encodestring(data, quotetabs=True)) == data
        assert decodestring(encodestring(data, header=True), header=True) == data
    # the fallback can split an `=XX` escape across a soft line break, so this round trip fails
    every_byte = bytes(range(256))
    assert (decodestring(encodestring(every_byte)) == every_byte) == use_native
    assert decodestring(encodestring(every_byte, quotetabs=True)) == every_byte

    # encode/decode on streams
    out = io.BytesIO()
    encode(io.BytesIO(b'one two\nthree\t\n'), out, quotetabs=True)
    assert out.getvalue() == b'one=20two\nthree=09\n'
    out = io.BytesIO()
    encode(io.BytesIO(b'a b'), out, quotetabs=False, header=True)
    assert out.getvalue() == b'a_b'
    out = io.BytesIO()
    decode(io.BytesIO(b'one=20two=\nthree\n'), out)
    assert out.getvalue() == b'one twothree\n'
    out = io.BytesIO()
    decode(io.BytesIO(b'a_b'), out, header=True)
    assert out.getvalue() == b'a b'

quopri.b2a_qp, quopri.a2b_qp = native

# only binascii accepts an ASCII str
assert decodestring('caf=C3=A9') == b'caf\xc3\xa9'

# === Files opened from a mount ===
plain_path = root / 'plain.txt'
encoded_path = root / 'encoded.txt'
with open(plain_path, 'wb') as f:
    f.write(b'caf\xc3\xa9 au lait \n')

with open(plain_path, 'rb') as src, open(encoded_path, 'wb') as dst:
    encode(src, dst, quotetabs=False)
with open(encoded_path, 'rb') as f:
    assert f.read() == b'caf=C3=A9 au lait=20\n'

with open(encoded_path, 'rb') as src:
    out = io.BytesIO()
    decode(src, out)
    assert out.getvalue() == b'caf\xc3\xa9 au lait \n'

# === Errors ===
try:
    encodestring('text')
    assert False, 'expected TypeError'
except TypeError as exc:
    assert str(exc) == "a bytes-like object is required, not 'str'"

try:
    decodestring(None)
    assert False, 'expected TypeError'
except TypeError as exc:
    assert str(exc) == "argument should be bytes, buffer or ASCII string, not 'NoneType'"

try:
    decodestring('caf\xe9')
    assert False, 'expected ValueError'
except ValueError as exc:
    assert str(exc) == 'string argument should contain only ASCII characters'

try:
    encode(io.BytesIO(b'x'), io.BytesIO())
    assert False, 'expected TypeError'
except TypeError as exc:
    assert str(exc) == "encode() missing 1 required positional argument: 'quotetabs'"
