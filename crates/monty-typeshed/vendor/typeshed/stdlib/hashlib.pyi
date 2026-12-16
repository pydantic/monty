# Based on python/typeshed's `stdlib/hashlib.pyi`, `_hashlib.pyi` and
# `_blake2.pyi`, cut down to what Monty implements at runtime — `file_digest`
# and `scrypt` are absent so type checking rejects them up front instead of
# letting them fail with `AttributeError`. Extend in lockstep with
# `crates/monty/src/modules/hashlib.rs`.

import sys
from typing import Final, Literal, final, overload

from _typeshed import ReadableBuffer
from _typeshed._monty import _Hash, _HashXof

if sys.version_info >= (3, 15):
    __all__ = [
        "md5",
        "sha1",
        "sha224",
        "sha256",
        "sha384",
        "sha512",
        "blake2b",
        "blake2s",
        "sha3_224",
        "sha3_256",
        "sha3_384",
        "sha3_512",
        "shake_128",
        "shake_256",
        "new",
        "algorithms_guaranteed",
        "algorithms_available",
        "pbkdf2_hmac",
    ]
elif sys.version_info >= (3, 11):
    __all__ = (
        "md5",
        "sha1",
        "sha224",
        "sha256",
        "sha384",
        "sha512",
        "blake2b",
        "blake2s",
        "sha3_224",
        "sha3_256",
        "sha3_384",
        "sha3_512",
        "shake_128",
        "shake_256",
        "new",
        "algorithms_guaranteed",
        "algorithms_available",
        "file_digest",
        "pbkdf2_hmac",
    )
else:
    __all__ = (
        "md5",
        "sha1",
        "sha224",
        "sha256",
        "sha384",
        "sha512",
        "blake2b",
        "blake2s",
        "sha3_224",
        "sha3_256",
        "sha3_384",
        "sha3_512",
        "shake_128",
        "shake_256",
        "new",
        "algorithms_guaranteed",
        "algorithms_available",
        "pbkdf2_hmac",
    )

@final
class blake2b:
    MAX_DIGEST_SIZE: Final = 64
    MAX_KEY_SIZE: Final = 64
    PERSON_SIZE: Final = 16
    SALT_SIZE: Final = 16
    block_size: int
    digest_size: int
    name: str
    def __new__(
        cls,
        data: ReadableBuffer = b'',
        /,
        *,
        digest_size: int = 64,
        key: ReadableBuffer = b'',
        salt: ReadableBuffer = b'',
        person: ReadableBuffer = b'',
        fanout: int = 1,
        depth: int = 1,
        leaf_size: int = 0,
        node_offset: int = 0,
        node_depth: int = 0,
        inner_size: int = 0,
        last_node: bool = False,
        usedforsecurity: bool = True,
        string: ReadableBuffer | None = None,
    ) -> blake2b: ...
    def copy(self) -> blake2b: ...
    def digest(self) -> bytes: ...
    def hexdigest(self) -> str: ...
    def update(self, data: ReadableBuffer, /) -> None: ...

@final
class blake2s:
    MAX_DIGEST_SIZE: Final = 32
    MAX_KEY_SIZE: Final = 32
    PERSON_SIZE: Final = 8
    SALT_SIZE: Final = 8
    block_size: int
    digest_size: int
    name: str
    def __new__(
        cls,
        data: ReadableBuffer = b'',
        /,
        *,
        digest_size: int = 32,
        key: ReadableBuffer = b'',
        salt: ReadableBuffer = b'',
        person: ReadableBuffer = b'',
        fanout: int = 1,
        depth: int = 1,
        leaf_size: int = 0,
        node_offset: int = 0,
        node_depth: int = 0,
        inner_size: int = 0,
        last_node: bool = False,
        usedforsecurity: bool = True,
        string: ReadableBuffer | None = None,
    ) -> blake2s: ...
    def copy(self) -> blake2s: ...
    def digest(self) -> bytes: ...
    def hexdigest(self) -> str: ...
    def update(self, data: ReadableBuffer, /) -> None: ...

@overload
def new(
    name: Literal['shake_128', 'shake_256'],
    data: ReadableBuffer = b'',
    *,
    usedforsecurity: bool = True,
    string: ReadableBuffer | None = None,
) -> _HashXof: ...
@overload
def new(
    name: Literal['blake2b'],
    data: ReadableBuffer = b'',
    *,
    digest_size: int = 64,
    key: ReadableBuffer = b'',
    salt: ReadableBuffer = b'',
    person: ReadableBuffer = b'',
    fanout: int = 1,
    depth: int = 1,
    leaf_size: int = 0,
    node_offset: int = 0,
    node_depth: int = 0,
    inner_size: int = 0,
    last_node: bool = False,
    usedforsecurity: bool = True,
    string: ReadableBuffer | None = None,
) -> blake2b: ...
@overload
def new(
    name: Literal['blake2s'],
    data: ReadableBuffer = b'',
    *,
    digest_size: int = 32,
    key: ReadableBuffer = b'',
    salt: ReadableBuffer = b'',
    person: ReadableBuffer = b'',
    fanout: int = 1,
    depth: int = 1,
    leaf_size: int = 0,
    node_offset: int = 0,
    node_depth: int = 0,
    inner_size: int = 0,
    last_node: bool = False,
    usedforsecurity: bool = True,
    string: ReadableBuffer | None = None,
) -> blake2s: ...
@overload
def new(name: str, data: ReadableBuffer = b'', *, usedforsecurity: bool = True, string: ReadableBuffer | None = None) -> _Hash: ...
def md5(data: ReadableBuffer = b'', *, usedforsecurity: bool = True, string: ReadableBuffer | None = None) -> _Hash: ...
def sha1(data: ReadableBuffer = b'', *, usedforsecurity: bool = True, string: ReadableBuffer | None = None) -> _Hash: ...
def sha224(data: ReadableBuffer = b'', *, usedforsecurity: bool = True, string: ReadableBuffer | None = None) -> _Hash: ...
def sha256(data: ReadableBuffer = b'', *, usedforsecurity: bool = True, string: ReadableBuffer | None = None) -> _Hash: ...
def sha384(data: ReadableBuffer = b'', *, usedforsecurity: bool = True, string: ReadableBuffer | None = None) -> _Hash: ...
def sha512(data: ReadableBuffer = b'', *, usedforsecurity: bool = True, string: ReadableBuffer | None = None) -> _Hash: ...
def sha3_224(data: ReadableBuffer = b'', *, usedforsecurity: bool = True, string: ReadableBuffer | None = None) -> _Hash: ...
def sha3_256(data: ReadableBuffer = b'', *, usedforsecurity: bool = True, string: ReadableBuffer | None = None) -> _Hash: ...
def sha3_384(data: ReadableBuffer = b'', *, usedforsecurity: bool = True, string: ReadableBuffer | None = None) -> _Hash: ...
def sha3_512(data: ReadableBuffer = b'', *, usedforsecurity: bool = True, string: ReadableBuffer | None = None) -> _Hash: ...
def shake_128(data: ReadableBuffer = b'', *, usedforsecurity: bool = True, string: ReadableBuffer | None = None) -> _HashXof: ...
def shake_256(data: ReadableBuffer = b'', *, usedforsecurity: bool = True, string: ReadableBuffer | None = None) -> _HashXof: ...
def pbkdf2_hmac(hash_name: str, password: ReadableBuffer, salt: ReadableBuffer, iterations: int, dklen: int | None = None) -> bytes: ...

algorithms_guaranteed: set[str]
algorithms_available: set[str]
