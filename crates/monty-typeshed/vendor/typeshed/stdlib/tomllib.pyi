from collections.abc import Callable
from typing import Any, BinaryIO

__all__ = ["loads", "load", "TOMLDecodeError"]

# Inside the sandbox the exception is message-only: the `msg` / `doc` / `pos` /
# `lineno` / `colno` attributes CPython 3.14 adds are not available.
class TOMLDecodeError(ValueError): ...

def load(fp: BinaryIO, /, *, parse_float: Callable[[str], Any] = ...) -> dict[str, Any]: ...
def loads(s: str, /, *, parse_float: Callable[[str], Any] = ...) -> dict[str, Any]: ...
