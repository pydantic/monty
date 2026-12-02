# Based on python/typeshed's `stdlib/_operator.pyi`, cut down to what Monty implements at runtime:
# only `_compare_digest`, which `hmac` re-exports as `compare_digest`.
# Extend in lockstep with `crates/monty/src/modules/_operator.rs`.

from typing import AnyStr

def _compare_digest(a: AnyStr, b: AnyStr, /) -> bool: ...
