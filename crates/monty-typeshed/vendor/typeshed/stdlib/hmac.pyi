# Monty has no `_hashlib`, `bytearray` or `memoryview`: `compare_digest` comes from `_operator`,
# digest objects are hashlib's, and buffer parameters are `bytes`.
from _operator import _compare_digest
from _typeshed._monty import _Hash as _HashObject
from collections.abc import Callable
from types import ModuleType
from typing import overload
from typing_extensions import TypeAlias

_DigestMod: TypeAlias = str | Callable[[], _HashObject] | ModuleType

trans_5C: bytes
trans_36: bytes

digest_size: None

compare_digest = _compare_digest

# In reality digestmod has a default value, but the function always throws an error
# if the argument is not given, so we pretend it is a required argument.
@overload
def new(key: bytes, msg: bytes | None, digestmod: _DigestMod) -> HMAC: ...
@overload
def new(key: bytes, *, digestmod: _DigestMod) -> HMAC: ...

class HMAC:
    __slots__ = ("_hmac", "_inner", "_outer", "block_size", "digest_size")
    digest_size: int
    block_size: int
    @property
    def name(self) -> str: ...
    def __init__(self, key: bytes, msg: bytes | None = None, digestmod: _DigestMod = "") -> None: ...
    def update(self, msg: bytes) -> None: ...
    def digest(self) -> bytes: ...
    def hexdigest(self) -> str: ...
    def copy(self) -> HMAC: ...

def digest(key: bytes, msg: bytes, digest: _DigestMod) -> bytes: ...
