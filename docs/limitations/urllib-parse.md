# `urllib.parse`

`urllib.parse` is the only bundled submodule of `urllib`.
Imports of `urllib.request`, `urllib.error`, `urllib.response` and `urllib.robotparser` fail without asking the host.

## Result objects

`urlparse()`, `urlsplit()` and `urldefrag()` return read-only component properties on ordinary sandbox classes, not
named tuples.
Unpacking, indexing and slicing still work, but `isinstance(result, tuple)` is false and `len(result)`,
`reversed(result)`, ordering, concatenation and repetition are unsupported.
Instances can have additional attributes, and the result classes cannot be subscripted as generic types.
When passed to a host callback or returned from a session, results use the
[sandbox class representation](classes.md#crossing-the-host-boundary-pydantic_monty-pydanticmonty).
Pass `tuple(result)` to the host to send just the components.

`urlsplit()` returns a new result on each call, even when the arguments are identical.
It does not expose `cache_clear()`, `cache_info()`, `cache_parameters()` or `__wrapped__`.
Use `urllib.parse.clear_cache()` to clear the parsing and quoting caches.

## Binary input and warnings

`bytearray` and `memoryview` are not available, and `parse_qs()` and `parse_qsl()` do not accept other buffer types.
They still accept false values such as `0` and `[]` as empty queries, without CPython 3.14's deprecation warning.
Deprecated helpers such as `splittype()` likewise do not emit warnings.
Quoting, unquoting and result transcoding are limited to Monty's [supported codecs and error handlers](encoding.md).
