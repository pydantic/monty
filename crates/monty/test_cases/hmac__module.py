# hmac is vendored from CPython's own source; see crates/monty/stdlib/
import _operator
import hashlib
import hmac
import operator
import sys
from _operator import _compare_digest
from hmac import HMAC, compare_digest, digest, new

is_monty = sys.platform == 'monty'

# === Module identity and metadata ===
assert hmac.__name__ == 'hmac'
assert (hmac.new, hmac.digest, hmac.HMAC) == (new, digest, HMAC)
if is_monty:
    assert hmac.__file__ == '<stdlib>/hmac.py'
assert hmac.digest_size is None
assert HMAC.blocksize == 64
assert hmac.trans_5C[0] == 0x5C
assert hmac.trans_36[0] == 0x36

# === RFC 2202: HMAC-MD5 and HMAC-SHA-1 ===
assert new(b'\x0b' * 16, b'Hi There', 'md5').hexdigest() == '9294727a3638bb1c13f48ef8158bfc9d'
assert new(b'Jefe', b'what do ya want for nothing?', 'md5').hexdigest() == '750c783e6ab0b503eaa86e310a5db738'
assert new(b'\xaa' * 80, b'Test Using Larger Than Block-Size Key - Hash Key First', 'md5').hexdigest() == (
    '6b1ab7fe4bd7bf8f0b62e6ce61b9d0cd'
)
assert new(b'\x0b' * 20, b'Hi There', 'sha1').hexdigest() == 'b617318655057264e28bc0b6fb378c8ef146be00'
assert new(b'Jefe', b'what do ya want for nothing?', 'sha1').hexdigest() == ('effcdf6ae5eb2fa2d27416d5f184df9c259a7c79')

# === RFC 4231: HMAC-SHA-2 ===
key, msg = b'\x0b' * 20, b'Hi There'
assert new(key, msg, 'sha224').hexdigest() == '896fb1128abbdf196832107cd49df33f47b4b1169912ba4f53684b22'
assert new(key, msg, 'sha256').hexdigest() == 'b0344c61d8db38535ca8afceaf0bf12b881dc200c9833da726e9376c2e32cff7'
assert new(key, msg, 'sha384').hexdigest() == (
    'afd03944d84895626b0825f4ab46907f15f9dadbe4101ec682aa034c7cebc59cfaea9ea9076ede7f4af152e8b2fa9cb6'
)
assert new(key, msg, 'sha512').hexdigest() == (
    '87aa7cdea5ef619d4ff0b4241a1d6cb02379f4e2ce4ec2787ad0b30545e17cde'
    'daa833b7d6b8a702038b274eaea3f4e4be9d914eeb61f1702e696c203a126854'
)
# a key longer than the block size is hashed first
long_key = b'\xaa' * 131
long_msg = b'Test Using Larger Than Block-Size Key - Hash Key First'
assert new(long_key, long_msg, 'sha256').hexdigest() == (
    '60e431591ee0b67f0d8a26aacbf5b77f8e0bc6213728c5140546040f0ee37f54'
)
assert digest(long_key, long_msg, 'sha512').hex() == (
    '80b24263c7c1a3ebb71493c1dd7be8b49b46d1f41b4aeec1121b013783f8f352'
    '6b56d037e05f2598bd0fd2215d6a1e5295e64f73f63f0aec8b915a985d786598'
)

# === Object interface ===
h = new(b'key', b'msg', 'sha256')
assert isinstance(h, HMAC)
assert h.name == 'hmac-sha256'
assert h.digest_size == 32
assert h.block_size == 64
assert h.digest() == bytes.fromhex(h.hexdigest())
assert len(h.digest()) == 32
assert new(b'key', b'', 'sha512').block_size == 128
assert new(b'key', b'', 'sha3_256').block_size == 136
assert new(b'key', b'', 'md5').name == 'hmac-md5'

# update() is the same as passing msg up front, and digest() leaves the object usable
h = new(b'key', digestmod='sha256')
assert h.update(b'm') is None
first = h.digest()
h.update(b'sg')
assert h.digest() == new(b'key', b'msg', 'sha256').digest()
assert first == new(b'key', b'm', 'sha256').digest()
assert new(b'key', None, 'sha256').digest() == new(b'key', b'', 'sha256').digest()

# copy() is independent of the original
h1 = new(b'key', b'a', 'sha1')
h2 = h1.copy()
assert type(h2) is HMAC
assert h2 is not h1
h2.update(b'b')
assert h1.hexdigest() == new(b'key', b'a', 'sha1').hexdigest()
assert h2.hexdigest() == new(b'key', b'ab', 'sha1').hexdigest()
assert (h2.name, h2.digest_size, h2.block_size) == (h1.name, h1.digest_size, h1.block_size)

# HMAC() and new() agree, with digestmod given by keyword
assert HMAC(b'key', b'msg', digestmod='md5').digest() == new(b'key', b'msg', digestmod='md5').digest()

# === digestmod forms ===
expected = new(b'key', b'msg', 'sha256').digest()
assert new(b'key', b'msg', hashlib.sha256).digest() == expected
assert new(b'key', b'msg', lambda d=b'': hashlib.sha256(d)).digest() == expected
assert digest(b'key', b'msg', 'sha256') == expected
assert digest(b'key', b'msg', hashlib.sha256) == expected


class Sha256Module:
    """A PEP 247 module: an object with a `new()` constructor."""

    def new(self, data=b''):
        return hashlib.sha256(data)


assert new(b'key', b'msg', Sha256Module()).digest() == expected
assert digest(b'key', b'msg', Sha256Module()) == expected

# === Errors ===
for digestmod in ['', None, False]:
    try:
        new(b'key', b'msg', digestmod)
        assert False, 'expected TypeError'
    except TypeError as exc:
        assert str(exc) == "Missing required argument 'digestmod'."
try:
    new(b'key', b'msg')
    assert False, 'expected TypeError'
except TypeError as exc:
    assert str(exc) == "Missing required argument 'digestmod'."

for bad_key, type_name in [('key', 'str'), (1, 'int'), (None, 'NoneType')]:
    try:
        new(bad_key, b'msg', 'sha256')
        assert False, 'expected TypeError'
    except TypeError as exc:
        assert str(exc) == f"key: expected bytes or bytearray, but got '{type_name}'"

try:
    new(b'key', 'msg', 'sha256')
    assert False, 'expected TypeError'
except TypeError as exc:
    assert str(exc) == 'Strings must be encoded before hashing'

try:
    new(b'key', b'msg', 'nope')
    assert False, 'expected ValueError'
except ValueError as exc:
    assert str(exc) == 'unsupported hash algorithm nope'

try:
    digest(b'key', b'msg', 1234)
    assert False, 'expected AttributeError'
except AttributeError as exc:
    assert str(exc) == "'int' object has no attribute 'new'"

# === compare_digest ===
assert compare_digest(b'abc', b'abc') is True
assert compare_digest(b'abc', b'abd') is False
assert compare_digest(b'abc', b'ab') is False
assert compare_digest(b'', b'') is True
assert compare_digest(b'\xde\xad', b'\xde\xad') is True
assert compare_digest('abc', 'abc') is True
assert compare_digest('abc', 'abd') is False
assert compare_digest('abc', 'abcd') is False
assert compare_digest(h1.digest(), h1.copy().digest()) is True
# operands spanning several time-poll chunks
big = b'x' * 200_000
assert compare_digest(big, b'x' * 200_000) is True
assert compare_digest(big, b'x' * 199_999 + b'y') is False
assert compare_digest(big, big + b'x') is False
assert compare_digest('a' * 200_000, 'a' * 200_000) is True

for a, b, message in [
    ('abc', b'abc', "a bytes-like object is required, not 'str'"),
    (b'abc', 'abc', "a bytes-like object is required, not 'str'"),
    (None, b'abc', "a bytes-like object is required, not 'NoneType'"),
    (1, 2, "unsupported operand types(s) or combination of types: 'int' and 'int'"),
    ('abc', 1, "unsupported operand types(s) or combination of types: 'str' and 'int'"),
    ('é', 'é', 'comparing strings with non-ASCII characters is not supported'),
    ('abc', 'abcé', 'comparing strings with non-ASCII characters is not supported'),
]:
    try:
        compare_digest(a, b)
        assert False, 'expected TypeError'
    except TypeError as exc:
        assert str(exc) == message

# CPython's hmac uses OpenSSL's compare_digest; Monty's is _operator's
try:
    _compare_digest(b'a')
    assert False, 'expected TypeError'
except TypeError as exc:
    assert str(exc) == '_compare_digest expected 2 arguments, got 1'
try:
    _compare_digest(b'a', b'a', b'a')
    assert False, 'expected TypeError'
except TypeError as exc:
    assert str(exc) == '_compare_digest expected 2 arguments, got 3'
try:
    _compare_digest(a=b'a', b=b'a')
    assert False, 'expected TypeError'
except TypeError as exc:
    assert str(exc) == '_operator._compare_digest() takes no keyword arguments'
assert _compare_digest('abc', 'abc') is True
assert _compare_digest(b'abc', b'abd') is False
assert (_compare_digest.__module__, _compare_digest.__name__) == ('_operator', '_compare_digest')

# === _operator alongside the vendored operator ===
# operator imports _operator's docstring; on Monty its functions stay Python since _operator lacks them
assert operator.__doc__ == _operator.__doc__
assert operator.__doc__.startswith('Operator interface.')
assert operator.add(2, 3) == 5
