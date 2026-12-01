from collections.abc import Iterable, Iterator, Mapping, Sequence
from typing import AnyStr, ClassVar, Final, Generic, Literal, Protocol, Self, SupportsIndex, overload, type_check_only
from typing_extensions import TypeAlias

__all__ = [
    "urlparse",
    "urlunparse",
    "urljoin",
    "urldefrag",
    "urlsplit",
    "urlunsplit",
    "urlencode",
    "parse_qs",
    "parse_qsl",
    "quote",
    "quote_plus",
    "quote_from_bytes",
    "unquote",
    "unquote_plus",
    "unquote_to_bytes",
    "DefragResult",
    "ParseResult",
    "SplitResult",
    "DefragResultBytes",
    "ParseResultBytes",
    "SplitResultBytes",
]

uses_relative: Final[list[str]]
uses_netloc: Final[list[str]]
uses_params: Final[list[str]]
non_hierarchical: Final[list[str]]
uses_query: Final[list[str]]
uses_fragment: Final[list[str]]
scheme_chars: Final[str]

class _ResultMixinStr:
    __slots__ = ()
    def encode(self, encoding: str = "ascii", errors: str = "strict") -> _ResultMixinBytes: ...

class _ResultMixinBytes:
    __slots__ = ()
    def decode(self, encoding: str = "ascii", errors: str = "strict") -> _ResultMixinStr: ...

class _NetlocResultMixinBase(Generic[AnyStr]):
    __slots__ = ()
    @property
    def username(self) -> AnyStr | None: ...
    @property
    def password(self) -> AnyStr | None: ...
    @property
    def hostname(self) -> AnyStr | None: ...
    @property
    def port(self) -> int | None: ...

class _NetlocResultMixinStr(_NetlocResultMixinBase[str], _ResultMixinStr):
    __slots__ = ()

class _NetlocResultMixinBytes(_NetlocResultMixinBase[bytes], _ResultMixinBytes):
    __slots__ = ()

class _ResultTuple(Generic[AnyStr]):
    _fields: ClassVar[tuple[str, ...]]
    _field_defaults: ClassVar[dict[str, object]]
    def __iter__(self) -> Iterator[AnyStr]: ...
    @overload
    def __getitem__(self, key: SupportsIndex, /) -> AnyStr: ...
    @overload
    def __getitem__(self, key: slice, /) -> tuple[AnyStr, ...]: ...
    def __contains__(self, value: object, /) -> bool: ...
    def count(self, value: object, /) -> int: ...
    def index(self, value: object, start: SupportsIndex = 0, stop: SupportsIndex = ..., /) -> int: ...
    def _asdict(self) -> dict[str, AnyStr]: ...
    @classmethod
    def _make(cls, iterable: Iterable[AnyStr]) -> Self: ...
    def _replace(self, /, **kwds: AnyStr) -> Self: ...

class _DefragResultBase(_ResultTuple[AnyStr]):
    __match_args__: Final = ("url", "fragment")
    def __init__(self, url: AnyStr, fragment: AnyStr) -> None: ...
    @property
    def url(self) -> AnyStr: ...
    @property
    def fragment(self) -> AnyStr: ...

class _SplitResultBase(_ResultTuple[AnyStr]):
    __match_args__: Final = ("scheme", "netloc", "path", "query", "fragment")
    def __init__(self, scheme: AnyStr, netloc: AnyStr, path: AnyStr, query: AnyStr, fragment: AnyStr) -> None: ...
    @property
    def scheme(self) -> AnyStr: ...
    @property
    def netloc(self) -> AnyStr: ...
    @property
    def path(self) -> AnyStr: ...
    @property
    def query(self) -> AnyStr: ...
    @property
    def fragment(self) -> AnyStr: ...

class _ParseResultBase(_ResultTuple[AnyStr]):
    __match_args__: Final = ("scheme", "netloc", "path", "params", "query", "fragment")
    def __init__(self, scheme: AnyStr, netloc: AnyStr, path: AnyStr, params: AnyStr, query: AnyStr, fragment: AnyStr) -> None: ...
    @property
    def scheme(self) -> AnyStr: ...
    @property
    def netloc(self) -> AnyStr: ...
    @property
    def path(self) -> AnyStr: ...
    @property
    def params(self) -> AnyStr: ...
    @property
    def query(self) -> AnyStr: ...
    @property
    def fragment(self) -> AnyStr: ...

# Structured result objects for string data
class DefragResult(_DefragResultBase[str], _ResultMixinStr):
    def geturl(self) -> str: ...
    def encode(self, encoding: str = "ascii", errors: str = "strict") -> DefragResultBytes: ...

class SplitResult(_SplitResultBase[str], _NetlocResultMixinStr):
    def geturl(self) -> str: ...
    def encode(self, encoding: str = "ascii", errors: str = "strict") -> SplitResultBytes: ...

class ParseResult(_ParseResultBase[str], _NetlocResultMixinStr):
    def geturl(self) -> str: ...
    def encode(self, encoding: str = "ascii", errors: str = "strict") -> ParseResultBytes: ...

# Structured result objects for bytes data
class DefragResultBytes(_DefragResultBase[bytes], _ResultMixinBytes):
    def geturl(self) -> bytes: ...
    def decode(self, encoding: str = "ascii", errors: str = "strict") -> DefragResult: ...

class SplitResultBytes(_SplitResultBase[bytes], _NetlocResultMixinBytes):
    def geturl(self) -> bytes: ...
    def decode(self, encoding: str = "ascii", errors: str = "strict") -> SplitResult: ...

class ParseResultBytes(_ParseResultBase[bytes], _NetlocResultMixinBytes):
    def geturl(self) -> bytes: ...
    def decode(self, encoding: str = "ascii", errors: str = "strict") -> ParseResult: ...

def parse_qs(
    qs: AnyStr | None,
    keep_blank_values: bool = False,
    strict_parsing: bool = False,
    encoding: str = "utf-8",
    errors: str = "replace",
    max_num_fields: int | None = None,
    separator: str | bytes = "&",
) -> dict[AnyStr, list[AnyStr]]: ...
def parse_qsl(
    qs: AnyStr | None,
    keep_blank_values: bool = False,
    strict_parsing: bool = False,
    encoding: str = "utf-8",
    errors: str = "replace",
    max_num_fields: int | None = None,
    separator: str | bytes = "&",
) -> list[tuple[AnyStr, AnyStr]]: ...
@overload
def quote(string: str, safe: str | Iterable[int] = "/", encoding: str | None = None, errors: str | None = None) -> str: ...
@overload
def quote(string: bytes, safe: str | Iterable[int] = "/") -> str: ...
def quote_from_bytes(bs: bytes, safe: str | Iterable[int] = "/") -> str: ...
@overload
def quote_plus(string: str, safe: str | Iterable[int] = "", encoding: str | None = None, errors: str | None = None) -> str: ...
@overload
def quote_plus(string: bytes, safe: str | Iterable[int] = "") -> str: ...
def unquote(string: str | bytes, encoding: str = "utf-8", errors: str = "replace") -> str: ...
def unquote_to_bytes(string: str | bytes) -> bytes: ...
def unquote_plus(string: str, encoding: str = "utf-8", errors: str = "replace") -> str: ...
@overload
def urldefrag(url: str) -> DefragResult: ...
@overload
def urldefrag(url: bytes | None) -> DefragResultBytes: ...

# The values are passed through `str()` (unless they are bytes), so anything is valid.
_QueryType: TypeAlias = (
    Mapping[str, object]
    | Mapping[bytes, object]
    | Mapping[str | bytes, object]
    | Mapping[str, Sequence[object]]
    | Mapping[bytes, Sequence[object]]
    | Mapping[str | bytes, Sequence[object]]
    | Sequence[tuple[str | bytes, object]]
    | Sequence[tuple[str | bytes, Sequence[object]]]
)

@type_check_only
class _QuoteVia(Protocol):
    @overload
    def __call__(self, string: str, safe: str | bytes, encoding: str, errors: str, /) -> str: ...
    @overload
    def __call__(self, string: bytes, safe: str | bytes, /) -> str: ...

def urlencode(
    query: _QueryType,
    doseq: bool = False,
    safe: str | bytes = "",
    encoding: str | None = None,
    errors: str | None = None,
    quote_via: _QuoteVia = ...,
) -> str: ...
def urljoin(base: AnyStr, url: AnyStr | None, allow_fragments: bool = True) -> AnyStr: ...
@overload
def urlparse(url: str, scheme: str = "", allow_fragments: bool = True) -> ParseResult: ...
@overload
def urlparse(
    url: bytes | None, scheme: bytes | None | Literal[""] = "", allow_fragments: bool = True
) -> ParseResultBytes: ...
@overload
def urlsplit(url: str, scheme: str = "", allow_fragments: bool = True) -> SplitResult: ...
@overload
def urlsplit(
    url: bytes | None, scheme: bytes | None | Literal[""] = "", allow_fragments: bool = True
) -> SplitResultBytes: ...

# Requires an iterable of length 6
@overload
def urlunparse(components: Iterable[None]) -> Literal[b""]: ...  # type: ignore[overload-overlap]
@overload
def urlunparse(components: Iterable[AnyStr | None]) -> AnyStr: ...

# Requires an iterable of length 5
@overload
def urlunsplit(components: Iterable[None]) -> Literal[b""]: ...  # type: ignore[overload-overlap]
@overload
def urlunsplit(components: Iterable[AnyStr | None]) -> AnyStr: ...
def unwrap(url: str) -> str: ...
