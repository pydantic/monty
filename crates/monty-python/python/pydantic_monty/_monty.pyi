import sys
import uuid
from collections.abc import Awaitable, Iterable, Mapping
from pathlib import Path
from typing import Any, Callable, Literal, NoReturn, final

from opentelemetry.context import Context
from typing_extensions import Self, deprecated

from . import (
    AsyncSnapshot,
    ExternalResult,
    ExternalSettledResult,
    OsHandler,
    OSPolicy,
    PrintCallback,
    ResourceLimits,
    SyncSnapshot,
    TypeCheckFormat,
)
from .os_access import OsFunction

__all__ = [
    '__version__',
    '_install_telemetry',
    'NOT_HANDLED',
    'AsyncMonty',
    'AsyncMontySession',
    'AsyncMontyRemote',
    'AsyncMontyWebsocket',
    'CollectStreams',
    'CollectString',
    'ExternalModule',
    'Frame',
    'SourceRange',
    'Monty',
    'MontyClassProxy',
    'MontyClassTypeProxy',
    'MontyStdTypeProxy',
    'MontyConversionError',
    'MontyCrashedError',
    'MontyDisconnectError',
    'MontyError',
    'MontyFileHandle',
    'MontyNamedTuple',
    'MontyRefusedError',
    'MontyConfigurationError',
    'MontyConnectError',
    'MontySession',
    'MontyShutdown',
    'MontySyntaxError',
    'MontyRuntimeError',
    'MontyTypingError',
    'MountDir',
    'MontyComplete',
    'FunctionSnapshot',
    'NameLookupSnapshot',
    'FutureSnapshot',
    'AsyncFunctionSnapshot',
    'AsyncNameLookupSnapshot',
    'AsyncFutureSnapshot',
]
__version__: str

# Private native hook behind pydantic_monty.instrument_telemetry.
def _install_telemetry(tracer: Any | None, meter: Any | None, logger: Any | None) -> None: ...

NOT_HANDLED = object()

@final
class CollectStreams:
    """Collect printed output as `(stream, text)` tuples.

    Defaults to a 10 MiB cap. Pass `max_bytes=None` to disable (trusted hosts).
    Exceeding the cap fails the feed with `MontyRuntimeError` wrapping a
    `MemoryError`. Not covered by `ResourceLimits.max_memory`.
    The cap includes a fixed per-entry overhead (many tiny fragments).
    """

    def __new__(cls, max_bytes: int | None = 10 * 1024 * 1024) -> CollectStreams: ...
    @property
    def output(self) -> list[tuple[Literal['stdout', 'stderr'], str]]:
        """Collected output so far."""

@final
class CollectString:
    """Collect printed output as one concatenated string.

    Defaults to a 10 MiB cap. Pass `max_bytes=None` to disable (trusted hosts).
    Exceeding the cap fails the feed with `MontyRuntimeError` wrapping a
    `MemoryError`. Not covered by `ResourceLimits.max_memory`.
    """

    def __new__(cls, max_bytes: int | None = 10 * 1024 * 1024) -> CollectString: ...
    @property
    def output(self) -> str:
        """Collected output so far."""

@final
class MountDir:
    """A mount point mapping a virtual path to a host directory.

    The directory is opened here, and every feed this mount is passed to serves
    that same directory — so build one and reuse it. `'overlay'` writes live in
    each feed's own table and are discarded when the feed ends.

    Mounts passed to one feed must have distinct virtual paths and cover
    disjoint host directories: a mount whose host directory overlaps another's
    (the same directory, or one inside the other), or that repeats a virtual
    path, is rejected when the feed starts with a `MontyRuntimeError` wrapping
    a `ValueError`, since the stricter mount's mode could otherwise be bypassed
    through the other mount's paths.

    **Warning: `mode='read-write'` writes files from untrusted code to your
    real filesystem.**

    Those files are untrusted input; do not execute them. Importing counts as
    executing, and the import can be indirect: with a directory on `sys.path`
    mounted, sandboxed code can write `json.py`, or any module not yet
    imported, and the next `import` runs it. That includes imports made by
    `pydantic_monty` itself. `sys.path[0]` is the script's directory, or the
    cwd for `python -m`, `python -c` and the REPL.

    Tools also read files without an explicit import: `conftest.py`,
    `sitecustomize.py`, `.git/hooks/*`, `Makefile`, `.env`, `__pycache__`.

    The `'overlay'` default keeps writes in memory, so nothing reaches the host
    filesystem. Use `'read-write'` only with a directory that contains no code
    or config and is not on `sys.path` or any other execution path.

    ```python
    from pathlib import Path

    from pydantic_monty import Monty, MountDir

    with Monty() as pool, MountDir(host_path=Path('host-dir'), virtual_path='/data') as mount:
        with pool.checkout() as session:
            contents = session.feed_run("open('/data/notes.txt').read()", mount=mount)
    ```

    The directory is held open from construction until the mount is closed, not
    for the duration of a feed — so reusing one across feeds is free, and works
    the same inside a `with` block or outside it. `with` (or `close()`) is what
    hands the directory back; feeds passed a closed mount raise `ValueError`.
    Without it the directory stays open until the object is collected: a file
    descriptor on Unix, but on Windows that blocks renaming or deleting it.
    """

    host_path: str
    virtual_path: str
    mode: Literal['read-only', 'read-write', 'overlay']
    write_bytes_limit: int | None
    memory_usage_limit: int

    def __new__(
        cls,
        *,
        host_path: str | Path,
        virtual_path: str,
        mode: Literal['read-only', 'read-write', 'overlay'] = 'overlay',
        write_bytes_limit: int | None = None,
        memory_usage_limit: int = ...,
    ) -> MountDir:
        """Configure a mount point; validation happens here, not at feed time.

        All arguments are keyword-only: mount tools disagree on host-first
        (docker `-v`) vs virtual-first (nginx `alias`) ordering, so requiring
        names removes the ambiguity.

        Arguments:
            host_path: Real host directory to expose. Opened at construction;
                raises if it doesn't exist, isn't a directory, or cannot be
                opened — on macOS/BSD a search-only (`0o111`) directory is not
                mountable, though Linux accepts one. Sandbox code can never see
                this path or reach outside it. The mount tracks the directory
                itself rather than its name, so renaming it on the host does
                not detach the mount; on Windows the open handle prevents the
                host renaming or deleting it at all while the mount lives.
                Symlinks inside it are followed only if their targets are
                relative — an absolute target raises `PermissionError` in the
                sandbox even when it points back into the same mount.
            virtual_path: Absolute POSIX-style path prefix inside the sandbox
                (e.g. `'/data'`), regardless of host OS. Raises `TypeError`
                if not absolute.
            mode: `'read-only'` — reads only, writes raise `PermissionError`;
                `'read-write'` — writes through to the host directory, where
                the files persist after the feed (see the warning above);
                `'overlay'` (default) — reads fall through to the host, writes
                are captured in memory per feed and discarded when it ends.
            write_bytes_limit: Cap on cumulative bytes written through the
                mount within one feed; exceeding it raises `OSError` in the
                sandbox. Each directory created counts as 4,096 bytes. `None`
                (default) means unlimited.
            memory_usage_limit: Per-mount budget in bytes (default: monty-fs's
                `DEFAULT_MEMORY_USAGE_LIMIT`) shared by retained
                overlay data and transient filesystem results; an operation that
                would exceed it raises `MemoryError` in the sandbox.
        """

    def close(self) -> None:
        """Release the open host directory. Idempotent.

        Feeds passed this mount afterwards raise `ValueError`; the attributes
        above keep answering. Only Windows needs this — it refuses to rename or
        delete a directory while a handle to it is open — but `MountDir` also
        works as a context manager, which closes on exit.
        """

    def __enter__(self) -> MountDir: ...
    def __exit__(self, *args: object) -> bool: ...

class MontyError(Exception):
    """Base exception for all Monty interpreter errors.

    Catching `MontyError` will catch syntax, runtime, and typing errors from Monty.
    This exception is raised internally by Monty and cannot be constructed directly.
    """

    def exception(self) -> BaseException:
        """Returns the inner exception as a Python exception object."""

    def __str__(self) -> str:
        """Returns the exception message."""

@final
class MontySyntaxError(MontyError):
    """Raised when Python code has syntax errors or cannot be parsed by Monty.

    Inherits exception(), __str__() from MontyError.
    """

    def traceback(self) -> list[Frame]:
        """Returns the Monty traceback as a list of Frame objects."""

    def display(self, format: Literal['traceback', 'type-msg', 'msg'] = 'traceback') -> str:
        """Returns formatted exception string.

        Args:
            format: 'traceback' - full traceback with exception
                  'type-msg' - 'ExceptionType: message' format
                  'msg' - just the message
        """

@final
class MontyTypingError(MontyError):
    """Raised when type checking rejects a fed snippet.

    Type checking runs inside the worker subprocess; the diagnostics arrive
    pre-rendered as text, in the `type_check_format` chosen at checkout.

    Inherits exception(), __str__() from MontyError.
    Cannot be constructed directly from Python.
    """

    def display(self) -> str:
        """Returns the rendered type-check diagnostics."""

@final
class MontyRuntimeError(MontyError):
    """Raised when Monty code fails during execution.

    Inherits exception(), __str__() from MontyError.
    Additionally provides traceback() and display() methods.
    """

    def traceback(self) -> list[Frame]:
        """Returns the Monty traceback as a list of Frame objects."""

    def display(self, format: Literal['traceback', 'type-msg', 'msg'] = 'traceback') -> str:
        """Returns formatted exception string.

        Args:
            format: 'traceback' - full traceback with exception
                  'type-msg' - 'ExceptionType: message' format
                  'msg' - just the message
        """

@final
class MontyConversionError(MontyError):
    """Raised when a host value cannot be converted across the Monty/host boundary.

    A value Monty cannot represent — an `external_lookup` entry or an `inputs`
    value of an unsupported type — rejects the feed with this error rather than
    crossing into the sandbox. Inherits `exception()` (a native `TypeError`) and
    `__str__()` (the conversion message) from `MontyError`.
    """

@final
class Frame:
    """A single frame in a Monty traceback."""

    @property
    def filename(self) -> str:
        """The filename where the code is located."""

    @property
    def line(self) -> int:
        """Line number (1-based)."""

    @property
    def column(self) -> int:
        """Column number (1-based)."""

    @property
    def end_line(self) -> int:
        """End line number (1-based)."""

    @property
    def end_column(self) -> int:
        """End column number (1-based)."""

    @property
    def function_name(self) -> str | None:
        """The name of the function, or None for module-level code."""

    @property
    def source_line(self) -> str | None:
        """The source code line for preview in the traceback."""

    def dict(self) -> dict[str, int | str | None]:
        """dict of attributes."""

@final
class SourceRange:
    """Where the expression that suspended execution is in the source.

    Every snapshot exposes one as `position`: the call expression of a
    `FunctionSnapshot`, the name (or attribute access) of a
    `NameLookupSnapshot`, and the `await` the main task is blocked on
    for a `FutureSnapshot`. `start` and `end` are UTF-8 byte offsets into
    the source, `end` exclusive, so slice the encoded source:
    `source.encode()[position.start:position.end].decode()`. A worker that
    predates the field reports none: `filename` is then empty and both
    offsets 0.
    """

    def __new__(cls, *, filename: str, start: int, end: int) -> SourceRange: ...
    @property
    def filename(self) -> str:
        """The source the range indexes, named as in a traceback `Frame`:
        `<python-input-N>` for the session's N-th feed (a suspension inside a
        function defined by an earlier feed points into that feed), or
        `<string>` inside an `eval()` / `exec()` string."""

    @property
    def start(self) -> int:
        """UTF-8 byte offset where the expression starts."""

    @property
    def end(self) -> int:
        """UTF-8 byte offset where the expression ends (exclusive)."""

    def dict(self) -> dict[str, int | str]:
        """dict of attributes."""

    def __repr__(self) -> str: ...

@final
class MontyFileHandle:
    """Host-side handle to a file opened inside a Monty sandbox.

    Plain data holder — Monty never gives the host a live OS file descriptor.
    Exposed to callbacks (e.g. as the first argument of an `open` result or
    a `read`/`write` request) so they can route on `path` and branch on
    `mode`/`binary`/`readable`/`writable` without re-parsing the mode string.

    Construct one from a Python `open` OS handler to return a handle back to
    Monty: `MontyFileHandle('/data/foo.txt', 'r')`. The `mode` is canonicalized
    at construction (`'rt'` → `'r'`, `'r+b'` → `'rb+'`).
    """

    def __new__(cls, path: str, mode: str, *, position: int = 0) -> MontyFileHandle:
        """Construct a `MontyFileHandle` to return from an `open` OS callback.

        Arguments:
            path: Virtual sandbox path of the opened file (POSIX-style).
            mode: Python `open()` mode string. Parsed and canonicalized at
                construction, so `'rt'` becomes `'r'` and `'r+b'` becomes
                `'rb+'`. Raises `ValueError` for malformed or unsupported
                modes (e.g. `'x'`).
            position: Initial position for sized/line/seek operations (char
                index in text mode, byte index in binary mode). Almost always
                `0` for a freshly opened file.
        """

    @property
    def path(self) -> str:
        """Virtual sandbox path of the open file (always POSIX-style, never a host path)."""

    @property
    def mode(self) -> str:
        """Canonical Python `open()` mode string for this file (e.g. `'r'`, `'rb+'`, `'w'`)."""

    @property
    def position(self) -> int:
        """Current position for sized/line/seek operations.

        Char index in text mode, byte index in binary mode. `0` for a freshly
        opened file.
        """

    @property
    def binary(self) -> bool:
        """`True` if the mode opens the file in binary form (`'rb'`, `'wb'`, …)."""

    @property
    def readable(self) -> bool:
        """`True` if the mode permits `read()` (`'r'`, `'r+'`, `'w+'`, `'a+'`, and binary variants)."""

    @property
    def writable(self) -> bool:
        """`True` if the mode permits `write()` (`'w'`, `'a'`, `'r+'`, `'w+'`, `'a+'`, and binary variants)."""

@final
class ExternalModule:
    """A host module for `external_modules`: its attributes, optional `.pyi` stubs and id.

    `attrs` is copied at construction: callables cross as host functions, nested
    `ExternalModule`s as submodules (`import pkg.sub`), other values as attributes;
    keys starting with `_` are not exposed. A module returned from the sandbox decodes
    to an `ExternalModule` with the id it imported with.
    """

    def __new__(
        cls, attrs: dict[str, Any], *, stubs: str | None = None, id: uuid.UUID | None = None
    ) -> ExternalModule: ...
    @property
    def attrs(self) -> dict[str, Any]:
        """A copy of the module's attributes."""

    @property
    def stubs(self) -> str | None:
        """The module's `.pyi` source; needed for type checking unless the checker supplies it.
        Submodule stubs form a package tree."""

    @property
    def id(self) -> uuid.UUID:
        """Identity of the module, carried by every import of it."""

    def __repr__(self) -> str: ...
    def __eq__(self, value: object, /) -> bool: ...

@final
class MontyClassProxy:
    """Read-only proxy for a class instance the host has no original object for:
    a sandbox-defined instance, or a host-sent one after a session restore (the
    instance store never survives `load_session` / `load_snapshot`). It keeps the
    instance's `id`, so passed back in it resolves to the live sandbox object
    (`attributes` not applied; a freed one raises) or, after a restore, re-enters
    as a host-backed copy built from `attributes`.

    `==` and `hash()` follow the sandbox class where the host can replay it: a
    `@dataclass` compares (and, when frozen, hashes) its fields. Sandbox code
    never runs on the host, so a user-defined `__eq__` is replaced by `id`
    comparison, as is any rule for a proxy whose attributes hold a host
    object (whose own `__eq__` / `__hash__` would run). The hash follows `==`: the compared fields, or the `id` (even
    for a user-defined `__hash__`). A class the sandbox cannot hash raises
    `TypeError` from `hash()`, and proxies nested over 1000 deep through their
    fields raise `RecursionError`.
    """

    @property
    def name(self) -> str:
        """Class name of the instance (e.g. `'Point'`)."""

    @property
    def id(self) -> uuid.UUID:
        """Identity of the instance, the id the sandbox resolves it by when passed back."""

    @property
    def is_dataclass(self) -> bool:
        """Whether the instance was a dataclass on the side that produced it."""

    @property
    def attributes(self) -> dict[str, Any]:
        """A copy of the instance's attributes as a plain dict; editing it changes nothing."""

    def __repr__(self) -> str: ...
    def __eq__(self, value: object, /) -> bool: ...
    def __hash__(self) -> int: ...

@final
class MontyClassTypeProxy:
    """Read-only proxy for a sandbox-defined class or an unregistered host class.

    Passing it back resolves the class by `id`. Proxies compare and hash by `id`.
    """

    @property
    def name(self) -> str:
        """Name of the class (e.g. `'Point'`)."""

    @property
    def id(self) -> uuid.UUID:
        """Identity of the class, the id the sandbox resolves it by when passed back."""

    @property
    def is_dataclass(self) -> bool:
        """Whether the class is a dataclass on the side that produced it."""

    @property
    def attributes(self) -> dict[str, Any]:
        """A copy of the eager class attrs that crossed with the class, as a plain dict; editing it changes nothing."""

    def __repr__(self) -> str: ...
    def __eq__(self, value: object, /) -> bool: ...
    def __hash__(self) -> int: ...

class MontyNamedTuple(tuple[Any, ...]):
    """A namedtuple returned by the sandbox: a tuple whose fields are also attributes.

    It supports the instance API of `collections.namedtuple` (`p.x`, `_fields`, `_asdict()`, `_replace()`,
    `_make()`), but every sandbox namedtuple type shares this one class, so `type(p)` is `MontyNamedTuple`
    and the sandbox's type name is `p._type_name`, such as `'Point'` or `'os.stat_result'`.
    """

    _type_name: str
    """The sandbox type name, qualified by its module unless it is a built-in or `__main__` type."""
    _fields: tuple[str, ...]
    """The field names, in order."""

    def __new__(cls, type_name: str, fields: tuple[str, ...], values: Iterable[Any]) -> Self: ...
    def __getattr__(self, name: str) -> Any: ...
    @property
    def _field_defaults(self) -> dict[str, Any]:
        """Always empty: sandbox namedtuples cross without their defaults."""

    def _make(self, iterable: Iterable[Any]) -> Self:
        """A new namedtuple of the same type from a sequence or iterable."""

    def _replace(self, /, **kwds: Any) -> Self:
        """A new namedtuple of the same type with the given fields replaced."""

    if sys.version_info >= (3, 13):
        def __replace__(self, /, **kwds: Any) -> Self: ...

    def _asdict(self) -> dict[str, Any]:
        """A new dict mapping field names to values."""

    # tuple methods a field of the same name shadows, as on a real namedtuple
    @property
    def count(self) -> Any: ...  # pyright: ignore[reportIncompatibleMethodOverride]
    @property
    def index(self) -> Any: ...  # pyright: ignore[reportIncompatibleMethodOverride]

@final
class MontyStdTypeProxy:
    """Read-only proxy for a builtin function, or a type object outside the
    data-type allowlist, returned from the sandbox: `open`, `type(print)`,
    `functools.partial`. Only the name crosses, so the host never holds a live
    callable built from sandbox output. Passed back in, it is the builtin again.
    """

    @property
    def kind(self) -> Literal['function', 'type']:
        """`'function'` for a builtin function, `'type'` for a type object."""

    @property
    def name(self) -> str:
        """The name the sandbox renders the builtin as (`'open'`, `'functools.partial'`)."""

    def __repr__(self) -> str: ...
    def __eq__(self, value: object, /) -> bool: ...
    def __hash__(self) -> int: ...

@final
class MontyCrashedError(MontyError):
    """Raised when the sandbox is gone and the session with it.

    This is the failure mode subprocess pools exist to contain: the worker is
    gone — segfault, allocator abort, external kill, `request_timeout`
    watchdog, or a fatal error it announced before exiting — but the host
    process is unharmed and the pool replaces it. A remote server also reports
    its own failure to start a worker this way. Catch this error to retry or
    report; the message says which happened.

    `exit_status` is `None` whenever the process could not be reaped, which
    includes every remote worker.

    Cannot be constructed directly from Python.
    """

    @property
    def timed_out(self) -> bool:
        """`True` when a client-side elapsed-time or CPU watchdog killed the worker."""

    @property
    def exit_status(self) -> int | None:
        """Exit code of the dead worker when the OS reported one (signal deaths report `None`)."""

@final
class MontyDisconnectError(MontyError):
    """Raised when a remote worker's stream ended mid-session (remote transport only).

    The local analogue is `MontyCrashedError`. The sandbox may have died, the
    connection may have dropped, or the server may have ended the session by
    policy — an idle, session, or turn timeout, or being over capacity (a
    worker out of memory is reported as `MemoryError` instead). A server that
    did so says which in `status_code`,
    `status_message` and `cause`; otherwise this error claims no more than
    that the stream went away. The request may have run; do not replay it
    automatically.

    Cannot be constructed directly from Python.
    """

    @property
    def status_code(self) -> str | None:
        """The gRPC status code the server ended the stream with, by its canonical
        name (`DEADLINE_EXCEEDED`, `RESOURCE_EXHAUSTED`, ...); `OK` when it simply
        finished the stream; `None` for a transport failure."""

    @property
    def status_message(self) -> str | None:
        """The message on that status, or `None` without one."""

    @property
    def cause(self) -> str | None:
        """The policy reason the server attached to the status, in `snake_case`
        (`idle_timeout`, `session_timeout`, `turn_timeout`, `capacity`, ...), or
        `None` when it attached none this client knows."""

    @property
    def transport_error(self) -> str | None:
        """The recorded transport or protocol error, or `None` when the server sent a status."""

@final
class MontyConnectError(MontyError):
    """Raised when a remote connection fails before a session opens.

    This includes invalid URLs, DNS and TLS failures, timeouts, HTTP responses
    that are not gRPC, and unexpected gRPC statuses. Nothing ran.
    Cannot be constructed directly from Python.
    """

    @property
    def status_code(self) -> str | None:
        """The canonical gRPC code, or `None` when the server sent no status."""

    @property
    def status_message(self) -> str | None:
        """The server's status message, or `None`."""

    @property
    def cause(self) -> str | None:
        """The recognized policy reason in `monty-cause`, in `snake_case`, or `None`."""

    @property
    def transport_error(self) -> str | None:
        """The underlying transport error, or `None` when the server sent a status."""

@final
class MontyConfigurationError(MontyError):
    """Raised for invalid pool settings, malformed request metadata, or settings incompatible with the remote server.

    CPU-mode pools and servers require a finite client `request_timeout`.
    A worker or server refusing the session's configuration (deeply nested
    `type_check_stubs`, an unknown profile) raises it as `session refused: …`
    from the session's first request, which did not run, or from
    `get_session_id()` when it opens the session alone; the session is lost.
    Options the binding checks itself, such as `os_policy`, raise `TypeError`
    or `ValueError` from `checkout()` instead.
    Cannot be constructed directly from Python.
    """

@final
class MontyRefusedError(MontyError):
    """Raised when the remote server refused to open a session's stream (remote transport only).

    The server was at capacity (`capacity`, or `caller_cap` for this caller's
    share of it), could start no worker (`worker_unavailable`), or rejected
    the caller's credentials (`unauthenticated`) or what a valid credential
    asked for (`permission_denied`); it says which in `status_code`,
    `status_message` and `cause`. No session existed,
    so nothing ran. `retryable` identifies temporary refusals. A
    server that could not be reached, that answered with any other status
    (such as `UNIMPLEMENTED` from a URL that is no Monty server), or that is
    no gRPC server at all (such as a web server's page), raises `MontyConnectError`
    instead.

    Cannot be constructed directly from Python.
    """

    @property
    def status_code(self) -> str | None:
        """The gRPC status code the server refused with, by its canonical name
        (`RESOURCE_EXHAUSTED`, `UNAUTHENTICATED`, `PERMISSION_DENIED`, ...)."""

    @property
    def status_message(self) -> str | None:
        """The message on that status, or `None` without one."""

    @property
    def cause(self) -> str | None:
        """The policy reason the server attached to the status, in `snake_case`
        (`capacity`, `caller_cap`, `unauthenticated`, `permission_denied`,
        `worker_unavailable`, ...), or `None` when it attached none this client knows."""

    @property
    def retryable(self) -> bool:
        """`True` for `RESOURCE_EXHAUSTED` or `UNAVAILABLE`, not for credential errors.

        This property classifies the status code. The server requests an
        automatic checkout retry with `Retry-After`.
        """

    @property
    def retry_after(self) -> float | None:
        """Suggested delay in seconds from a single valid `Retry-After`, or `None`.

        Both delay-seconds and HTTP dates are accepted. Past dates give zero;
        delays are capped at one hour.
        The pool retries a refused checkout once for a delay of at most two
        seconds, within the five-second retry budget and the original
        checkout and dial deadlines.
        """

@final
class MontyShutdown(MontyError):
    """Raised when the remote server is shutting down (remote transport only).

    Not an error in your code, which is why it is the one exception here
    without an `Error` suffix; it still subclasses `MontyError`. The request
    that raised it **did not run**, so re-running it on a fresh session is
    safe.

    `dump` is what restores the session on a new one, with
    `session.load_session` (idle, between feeds) or `session.load_snapshot`
    (suspended mid-feed): the session's ID from a server that stores sessions.
    It is `None` from a server that stores nothing, for an ephemeral session,
    or when the server could not store the session in time.

    One caveat: if the interrupted request was answering a suspension (an
    external function or `os` callback), the host already ran that call and
    the restored session re-announces it, so it runs again. Make such
    callbacks idempotent if you intend to restore across a shutdown.

    Cannot be constructed directly from Python.
    """

    @property
    def dump(self) -> bytes | None:
        """What `load_session` / `load_snapshot` restores, or `None` when there is nothing to load."""

@final
class Monty:
    """
    Sync context manager owning a pool of `monty` subprocess workers.

    Monty processes can never be made fully crash-proof against memory errors
    (stack overflow, allocator aborts), so execution always happens in worker
    subprocesses: a crashed worker raises `MontyCrashedError` and is replaced
    transparently — the host Python process is never at risk.

    ```python
    with Monty() as pool:
        with pool.checkout() as session:
            result = session.feed_run('1 + 1')
    ```
    """

    def __new__(
        cls,
        *,
        binary_path: str | Path | None = None,
        min_processes: int = 1,
        max_processes: int | None = None,
        checkout_timeout: float | None = None,
        request_timeout: float | None = None,
        execution_clock: Literal['wall', 'cpu'] = 'wall',
        max_checkouts_per_worker: int | None = 1000,
        feed_duration_limit_grace: float | None = 1.0,
        turn_duration_limit_grace: float | None = 1.0,
        pre_warm: int = 0,
    ) -> Self:
        """
        Configure a worker pool; the workers are spawned by `with`.

        Arguments:
            binary_path: Path to the `monty` CLI binary. When omitted it is
                resolved from the `MONTY_BIN` environment variable, the
                environment's scripts directory (where the `pydantic-monty-runtime`
                dependency installs it), or `PATH`.
            min_processes: Workers spawned eagerly, and a floor on live workers:
                while the pool is open, background refills restore it after a
                worker is recycled, crashes or is discarded.
            pre_warm: Idle workers to keep ready beyond those checked out: each
                one a checkout takes is replaced in the background, so the next
                checkout usually finds one ready. They count against
                `max_processes`; a larger `pre_warm` raises `MontyConfigurationError`.
            max_processes: Cap on live workers (defaults to the CPU count);
                checkouts beyond it wait for a worker to be returned.
            checkout_timeout: Seconds `checkout()` waits for a free worker
                before raising `TimeoutError`. `None` waits forever.
            request_timeout: Per-turn client-side deadline in seconds — a worker
                that exceeds it is killed and the call raises `MontyCrashedError`
                with `timed_out=True`. Trusted synchronous span and log callbacks
                delay enforcement while they run. Backstops sandbox `limits`.
            execution_clock: Clock for all sessions in this pool. Defaults to wall time.
                CPU mode is Linux-only and requires a finite `request_timeout`.
            max_checkouts_per_worker: Recycle a worker after this many sessions,
                bounding how long a leaking or compromised worker keeps serving.
                `0` and `1` both run every session in a fresh process; `None` never recycles.
            feed_duration_limit_grace: Seconds beyond `max_feed_duration_secs` on
                the selected clock (`None` disables). CPU mode uses an independent OS counter.
                This lets the sandbox raise `TimeoutError` before the worker is killed.
                Resuming does not renew feed grace. `request_timeout` remains independent.
            turn_duration_limit_grace: The same, for `max_turn_duration_secs`.
        """

    def __enter__(self) -> Self: ...
    def __exit__(self, *args: Any) -> None: ...
    def checkout(
        self,
        *,
        script_name: str = 'main.py',
        import_prelude: bool = True,
        limits: ResourceLimits | None = None,
        type_check: bool = False,
        type_check_stubs: str | None = None,
        type_check_format: TypeCheckFormat | None = None,
        type_check_color: bool = False,
        assert_message_annotations: bool | int = ...,
        print_flush_interval: float | None = None,
        os_policy: OSPolicy | None = None,
        external_modules: Mapping[str, ExternalModule | Callable[[], ExternalModule]] | None = None,
    ) -> MontySession:
        """
        Prepare a REPL session served by a dedicated worker.

        The worker is checked out of the pool by `with` on the returned
        session and returned to the pool when the `with` block exits.

        Arguments:
            script_name: Name used in tracebacks and error messages, and the
                basis of the sandbox's `__file__`: its final path component
                placed under the working directory the feed starts in
                (`/main.py` by default).
            import_prelude: Start the session with a `lazy import` of
                [common standard library modules](https://pydantic.dev/docs/monty/limitations/modules/#import-prelude)
                such as `json` and `math`, each loaded on first use of its name.
                `inputs` and assignments rebind those names, but `external_lookup`
                is not asked for a name while its prelude binding stands.
                Set to `False` to require explicit imports. A restored session
                keeps the bindings of its dump.
            limits: Resource limits enforced inside the worker, plus `max_suspensions`,
                which the pool enforces itself.
            type_check: Type-check each fed snippet before executing it; each
                successfully executed snippet is appended to the accumulated
                context used for type-checking subsequent snippets. Feeds with
                mounts prefer `.pyi` to `.py` when checking static imports.
            type_check_stubs: Stub declarations made available to type checking.
                A host module's own stub is the `stubs` of its `ExternalModule`
                in `external_modules`.
            type_check_format: How `MontyTypingError` diagnostics are rendered;
                `None` (the default) means `'full'`. Chosen here rather than on
                the error because the checker's structured diagnostics never
                leave the worker.
            type_check_color: Render diagnostics with ANSI colour escapes; only
                `'full'` and `'concise'` carry colour.
            assert_message_annotations: Give failed `assert` statements
                pytest-style introspected messages, e.g.
                `AssertionError: assert 2 == 5` — a deliberate divergence from
                CPython's empty `AssertionError`. On by default; set to `False`
                to restore CPython's behavior, or to an int >= 1 to customize
                the per-operand repr truncation length (default 120 bytes).
            print_flush_interval: How long, in seconds, the worker may hold
                buffered `print()` output before sending it, so that a burst
                of prints costs one callback rather than one each. `None` (the
                default) means 0.005; `0` restores line buffering, delivering
                each completed line on its own. Output is always flushed
                before a host call and before a run ends, so this only sets
                how far live output may lag — never what arrives, or in what
                order.
            os_policy: Session clock, sleep and random initialization policies;
                see `OSPolicy`. Defaults to the worker's clock in UTC and its
                entropy, with sleeps handled by the pool and capped at ten seconds.
            external_modules: Modules the session may import, keyed by name: an
                `ExternalModule` or a zero-argument factory returning one, called
                once per session when first needed. The mapping is read live and
                each entry validated when first imported, so modules may be
                added later. Non-bundled names the mapping lacks read the package
                `<cwd>/name/__init__.py`, else `<cwd>/name.py`, through the `os`
                handler and then the mounts, and run the file as sandbox code,
                raising `ModuleNotFoundError` when neither exists.
        """

@final
class MontySession:
    """
    A REPL session running in a dedicated `monty` subprocess worker.

    Obtained from `Monty.checkout()` and used as a context manager. Session
    state (globals, functions) persists across `feed_run` calls within the
    session. Entering an active session a second time raises `RuntimeError`.
    Reusing the context manager after exit starts a fresh session with its own host objects and module cache.
    """

    def __enter__(self) -> Self: ...
    def __exit__(self, *args: Any) -> None: ...
    def feed_run(
        self,
        code: str,
        *,
        inputs: dict[str, Any] | None = None,
        external_lookup: dict[str, Any] | None = None,
        print_callback: Callable[[Literal['stdout', 'stderr'], str], None]
        | CollectStreams
        | CollectString
        | None = None,
        mount: MountDir | list[MountDir] | None = None,
        cwd: str | None = None,
        os: OsHandler | None = None,
        skip_type_check: bool = False,
    ) -> Any:
        """
        Execute one snippet in the worker and return its result.

        Blocks the calling thread (with the GIL released) while the worker
        runs; external functions, the `os` fallback, and print callbacks are
        invoked inline on the calling thread. Their context-variable changes
        persist in the calling context. Async external functions are not supported
        here — use `AsyncMonty`.

        Arguments:
            code: The Python snippet to execute; its trailing expression value
                (if any) is converted to a Python object and returned.
            inputs: Values eagerly bound as globals before the snippet runs —
                every entry is converted and bound once, whether or not it is
                referenced. An object appearing under two names, or twice
                inside one value, is one sandbox object; a cyclic value
                raises `ValueError`.
            external_lookup: Host values resolving names the snippet leaves
                undefined, lazily and on demand: a callable entry becomes a host
                function the sandbox can call, any other value is converted and
                returned directly when the name is read, and an absent name
                raises `NameError`. The lazy counterpart to `inputs`; a name
                present in both is served by the eager `inputs` binding.
            print_callback: Receives the sandbox's `print()` output as
                `(stream, text)`, or a `CollectStreams` / `CollectString`
                collector. Defaults to the host process stdout/stderr.
            mount: Host directories mounted into the sandbox for this feed.
                Serviced by the pool on the host side — `'overlay'` writes
                live in the pool's per-feed mount table and are discarded when
                the feed ends.
            cwd: Switches the sandbox's working directory before this feed,
                an absolute virtual path. The directory persists across the
                session's feeds, including any `os.chdir()`, so `None` keeps
                the current one; the session's first feed defaults to its
                first mount's virtual path, or `/` without mounts.
                `os.getcwd()` reports it and relative paths resolve against
                it before reaching a mount or the `os` handler.
            os: Fallback handler for OS calls (e.g. filesystem access) not
                covered by a mount — an `OsHandler` such as an `AbstractOS`
                instance, called with keyword arguments.
            skip_type_check: Skip type checking for this feed even when the
                session was checked out with `type_check=True`.

        Raises:
            MontyRuntimeError: The code raised an exception (session survives).
            MontyTypingError: Type checking rejected the snippet (session survives).
            MontyCrashedError: The worker process died or hit `request_timeout`;
                the session is lost but the pool replaces the worker.
        """

    def feed_start(
        self,
        code: str,
        *,
        inputs: dict[str, Any] | None = None,
        external_lookup: dict[str, Any] | None = None,
        print_callback: PrintCallback | None = None,
        mount: MountDir | list[MountDir] | None = None,
        cwd: str | None = None,
        os: OsHandler | None = None,
        skip_type_check: bool = False,
    ) -> SyncSnapshot:
        """
        Start a snippet and return a snapshot at each external call, OS call,
        name lookup, or future resolution instead of driving to completion.

        Answer the snapshot with `snapshot.resume(...)`, which returns the next
        snapshot or a `MontyComplete`. Alternatively, supply `external_lookup`
        (and/or `os`) and drive the whole snippet with `snapshot.resume_auto()`,
        which answers each suspension from them automatically:

        ```python
        snapshot = session.feed_start(code, external_lookup={'fetch': fetch})
        while not isinstance(snapshot, MontyComplete):
            snapshot = snapshot.resume_auto()
        ```

        External calls, imports and name lookups return snapshots.
        `external_lookup` is captured for `resume_auto()`, which also answers
        imports from the session's `external_modules`.

        Use `snapshot.dump()` to checkpoint the worker mid-execution and
        `load_snapshot` to restore it.

        Arguments:
            code: The Python snippet to execute; its trailing expression value
                (if any) is the `MontyComplete.output` when the feed completes.
            inputs: Values eagerly bound as globals before the snippet runs —
                every entry is converted and bound once, whether or not it is
                referenced. An object appearing under two names, or twice
                inside one value, is one sandbox object; a cyclic value
                raises `ValueError`.
            external_lookup: Host functions and values, by name, that
                `resume_auto()` resolves external calls and undefined names
                against (as in `feed_run`). Captured for `resume_auto()`; not
                used by a plain `resume(...)`.
            print_callback: Receives the sandbox's `print()` output as
                `(stream, text)`, or a `CollectStreams` / `CollectString`
                collector. Defaults to the host process stdout/stderr.
            mount: Host directories mounted into the sandbox for the whole feed
                (there is no `mount=` on `resume`). `'overlay'` writes live in
                the pool's per-feed mount table and are discarded when the feed
                ends.
            cwd: The sandbox's working directory for the whole feed (there is
                no `cwd=` on `resume`); see `feed_run`. A dump taken mid-feed
                carries it, so `load_snapshot` needs none.
            os: Fallback handler for OS calls not covered by a mount — an
                `OsHandler` such as an `AbstractOS` instance. Consulted only by
                `resume_auto()` — `feed_start` always surfaces OS calls as
                snapshots.
            skip_type_check: Skip type checking for this feed even when the
                session was checked out with `type_check=True`.
        """

    def load_session(self, state: bytes) -> None:
        """
        Restore a session between feeds.

        This method should take data from `session.dump()` taken when no block of
        code is running (i.e. between feeds).

        Use `load_snapshot` for a dump taken mid-execution.

        Only load unmodified bytes from a trusted, compatible Monty producer.
        The caller must establish provenance and integrity; Monty does not authenticate
        snapshots. Invalid snapshots have no correctness or availability guarantees.
        Successful loading does not establish validity.

        The dump restores its `script_name` and type-check state.
        Checkout limits cap the restored limits. The execution clock must match.
        The `checkout()`'s `os_policy` replaces the dump's.
        The class-instance store starts empty — it is host state and
        never part of a dump, so restored `ClassInstance` values fall back to
        `MontyClassProxy` stand-ins and method calls on them fail. Raises if
        the dump is actually a suspended snapshot.
        """

    def load_snapshot(
        self,
        state: bytes,
        *,
        mount: MountDir | list[MountDir] | None = None,
        print_callback: PrintCallback | None = None,
        external_lookup: dict[str, Any] | None = None,
        os: OsHandler | None = None,
    ) -> SyncSnapshot:
        """
        Restore a snapshot generated while a block of code is running (e.g.
        after `feed_start`) and return the re-announced snapshot to resume.

        Use `load_session` for a dump taken between feeds.
        The snapshot trust requirements of `load_session` also apply here.

        Valid only on a fresh session, before any feed or load; raises
        `RuntimeError` otherwise. The dump restores its `script_name` and type-check state.
        Checkout limits cap the restored limits. The execution clock must match.
        The `checkout()`'s `os_policy` replaces the dump's.
        The class-instance store starts empty — it is host state and
        never part of a dump, so restored `ClassInstance` values fall back to
        `MontyClassProxy` stand-ins and method calls on them fail. Raises if
        the dump is actually an idle session.

        Arguments:
            state: Bytes from `snapshot.dump()`.
            mount: The suspended feed's mounts, never part of the dump — pass
                the same mounts the original feed used, or its filesystem
                calls degrade into unhandled OS calls. `'overlay'` writes made
                before the dump are not preserved (the restored overlay starts
                empty).
            print_callback: Receives the resumed feed's `print()` output, as
                on `feed_run`.
            external_lookup: Captured for `resume_auto()`, exactly as on
                `feed_start`; host state, never part of a dump, so a restored
                snapshot needs it again. A restored `FutureSnapshot`'s pending
                coroutines are gone (they lived in the previous process), so
                `resume_auto()` on it raises — resolve it manually with
                `resume({call_id: ...})`.
            os: Captured for `resume_auto()`, as above.
        """

    def dump(self) -> bytes:
        """
        Serialize the worker's session state (idle or suspended) to opaque
        bytes using monty's existing dump format. The session stays usable.
        """

    def install_dependencies(self, requirements: list[str]) -> None:
        """
        Install third-party Python packages into the session, making them
        importable by subsequent `feed_run` calls. Session-scoped and
        repeatable; an empty list is a no-op.

        Only supported by an embedded-CPython worker.
        Against the pure-Monty sandbox worker, or on a `uv` install failure
        (the error carries uv's stderr), raises `MontyRuntimeError`; the
        session stays usable. Bounded by the pool's `request_timeout`, so raise
        it for large dependency sets.

        Requirements are PEP 508 strings, e.g. `["httpx>=0.27", "numpy"]`.
        Dependencies a script declares inline via PEP 723 (`# /// script`) are
        installed automatically on `feed_run` and need no call here.
        """

    @property
    def worker_pid(self) -> int | None:
        """OS process id of this session's worker (diagnostics/tests).

        `None` when no worker is attached or a turn is currently in flight
        on another thread (the getter never blocks on a running turn).
        """

@final
class AsyncMonty:
    """
    Async context manager owning a pool of `monty` subprocess workers.

    The async counterpart of `Monty`: worker I/O is non-blocking, and
    external functions may be coroutines.

    ```python
    async with AsyncMonty() as pool:
        async with pool.checkout() as session:
            result = await session.feed_run('1 + 1')
    ```
    """

    def __new__(
        cls,
        *,
        binary_path: str | Path | None = None,
        min_processes: int = 1,
        max_processes: int | None = None,
        checkout_timeout: float | None = None,
        request_timeout: float | None = None,
        execution_clock: Literal['wall', 'cpu'] = 'wall',
        max_checkouts_per_worker: int | None = 1000,
        feed_duration_limit_grace: float | None = 1.0,
        turn_duration_limit_grace: float | None = 1.0,
        stream_async_calls: bool = False,
        pre_warm: int = 0,
    ) -> Self:
        """
        Configure a worker pool; the workers are spawned by `async with`.

        Arguments are identical to `Monty`, plus:

        Arguments:
            stream_async_calls: Let a call to an `async def` host function that
                the sandbox does not await at once go to the host without
                suspending the worker, saving a round trip per call; errors
                from such calls are raised at the `await`. Off by default, unlike
                `AsyncMontyRemote`. See [starting calls without waiting](https://pydantic.dev/docs/monty/host-functions#starting-calls-without-waiting).
        """

    async def __aenter__(self) -> Self: ...
    async def __aexit__(self, *args: Any) -> None: ...
    def checkout(
        self,
        *,
        script_name: str = 'main.py',
        import_prelude: bool = True,
        limits: ResourceLimits | None = None,
        type_check: bool = False,
        type_check_stubs: str | None = None,
        type_check_format: TypeCheckFormat | None = None,
        type_check_color: bool = False,
        assert_message_annotations: bool | int = ...,
        print_flush_interval: float | None = None,
        os_policy: OSPolicy | None = None,
        external_modules: Mapping[str, ExternalModule | Callable[[], Awaitable[ExternalModule]]] | None = None,
    ) -> AsyncMontySession:
        """
        Prepare a REPL session served by a dedicated worker.

        The worker is checked out of the pool by `async with` on the returned
        session and returned to the pool when the `async with` block exits.
        Arguments are identical to `Monty.checkout`, except that an
        `external_modules` factory returns an awaitable of the `ExternalModule`;
        the factories a feed needs at once are awaited concurrently.
        """

@final
class AsyncMontyRemote:
    """
    Async context manager owning a pool of remote `monty` workers reached over
    gRPC: one HTTP/2 connection to the configured URL, one stream per session.
    The intended peer is `monty-server` (the production server: one
    `monty subprocess` worker per stream, plus capacity/timeout policy and
    graceful drain), but any server that admits the stream and bridges it to
    a worker fits — e.g. the dev relay `scripts/grpc_relay.py`.

    Like `AsyncMonty`, but instead of spawning local subprocesses each checkout
    opens a stream to the configured URL. There is no sync counterpart — remote
    turns are network-bound. `checkout()` yields the same `AsyncMontySession`.
    `AsyncMontyWebsocket` is the same class under its former name.

    A `monty-server` enforces its own policy on top of the pool's. On SIGTERM
    drain it answers the session's next request with `MontyShutdown`, whose
    `dump` restores the session onto another server; every other server-side
    drop (idle, session or turn timeout, capacity) ends the stream with a
    status and raises `MontyDisconnectError` naming its `cause`; a stream it
    refuses to open raises `MontyRefusedError` the same way.

    A server that stores sessions gives each one an ID (`await session.get_session_id()`)
    instead of handing state back: `dump()` writes the current state to a
    record that never changes and returns its ID, and `load_session` /
    `load_snapshot` start a new session from either ID, in any process.
    `checkout(ephemeral=True)` opts a session out. When such a server drains,
    the session resumes on another server without the caller noticing (see
    `auto_resume`).

    ```python
    async with AsyncMontyRemote('http://127.0.0.1:8799') as pool:
        async with pool.checkout() as session:
            result = await session.feed_run('1 + 1')
    ```
    """

    def __new__(
        cls,
        url: str,
        *,
        max_processes: int | None = None,
        checkout_timeout: float | None = None,
        request_timeout: float | None = 10.0,
        metadata: Callable[[], Mapping[str, str]] | None = None,
        feed_duration_limit_grace: float | None = 1.0,
        turn_duration_limit_grace: float | None = 1.0,
        auto_resume: bool = True,
        max_decode_bytes: int | None = None,
        connect_headers: Callable[[], Mapping[str, str]] | None = None,
        stream_async_calls: bool = True,
        pre_warm: int = 0,
        pre_warm_wait: bool = True,
    ) -> Self:
        """
        Configure a remote worker pool; the connection is made by the first
        checkout, unless `pre_warm` opens sessions ahead of it.

        Arguments:
            url: `http://`/`https://` URL of the server — a relay, or any
                server that bridges a stream to a worker. `ws://`/`wss://`
                are read as those two. An `https://` certificate is verified
                against the operating system's trust store.
            max_processes: Cap on concurrent streams (defaults to the CPU
                count); checkouts beyond it wait.
            checkout_timeout: Seconds `checkout()` waits for capacity before
                raising `TimeoutError`. `None` waits forever.
                This deadline also bounds the wait and stream open for an automatic
                admission retry.
            request_timeout: Hard per-turn deadline in seconds (default 10.0) — a
                worker that exceeds it has its connection killed and the call
                raises `MontyCrashedError` with `timed_out=True`. It also bounds
                opening the stream, including the server's admission (30
                seconds when `None`). CPU-mode servers require a finite value;
                otherwise checkout raises `MontyConfigurationError`.
                Pass `None` to wait indefinitely with wall-mode servers.
                Under contention, this wall deadline can expire before a server
                CPU budget. Choose it for the expected budgets and scheduling delays.

                This deadline does not set the sleep cap. System sleeps return
                normally after at most `sleep_system_max` (default ten seconds),
                even if sandbox code asks for longer, unless `max_total_sleep_secs`
                would be exceeded. Use `os_policy` with
                `sleep='call_host'` and `OSAccess(max_sleep=None)` to handle full sleeps.

                Note that `install_dependencies` is a turn too, so the default
                10.0 is often too low for it — a real `uv pip install` can exceed
                it. Raise `request_timeout` when installing dependencies over
                the remote transport.
            max_decode_bytes: Per-frame host allocation budget in bytes. `None`
                keeps the protocol's 1 GiB ceiling. Values above 1 GiB are rejected
                at construction. Excludes wire buffers and Python conversion.
                Exhaustion ends the session with a protocol error without replay.
                Also caps each message's size, clamped between 64 KiB and the 256 MiB frame limit.
            stream_async_calls: Let a call to an `async def` host function that
                the sandbox does not await at once go to the host without
                suspending the worker, saving a network round trip per call;
                errors from such calls are raised at the `await`. On by default,
                unlike the subprocess `AsyncMonty`. See [starting calls without
                waiting](https://pydantic.dev/docs/monty/host-functions#starting-calls-without-waiting).
            connect_headers: The former name of `metadata`, accepted for one
                release with a `DeprecationWarning`; passing both raises
                `TypeError`.
            metadata: Called once per session, as it is entered and before
                any wait for pool capacity, to produce extra `str` to `str`
                request metadata for that session's stream — e.g. a token for
                infrastructure in front of the worker. It runs synchronously
                on the checking-out task, so it sees that task's contextvars
                and must not block. Monty never interprets the values; names
                are lowercase ASCII and values ASCII, duplicate names are
                last-wins, a `user-agent` entry is put in front of the default
                one, and a malformed name or value raises
                `MontyConfigurationError` as the session is entered.
            feed_duration_limit_grace: Client wall-time grace beyond
                `max_feed_duration_secs` when the server uses wall time.
                CPU mode uses the server's supervisor and grace instead.
                `None` disables this client backstop. `request_timeout` stays independent.
            turn_duration_limit_grace: The same, for `max_turn_duration_secs`.
            pre_warm: Sessions to keep open and ready, so a checkout takes one
                instead of dialing. `__aenter__` opens them (see `pre_warm_wait`)
                and they are replaced in the background as checkouts take them; a
                checkout waits for one already dialing. They count against
                `max_processes`; a larger `pre_warm` raises
                `MontyConfigurationError`. A server may close one that waits too
                long, which is then replaced. `metadata` is also called for each
                of these sessions, from a pool thread without the caller's
                contextvars. A checkout takes one only if its own `metadata` call
                returned the same value; otherwise it closes the ready sessions
                and dials for itself, so this helps only while `metadata` is stable:
                leave it off when one pool's checkouts send different metadata,
                such as per-user credentials.
            pre_warm_wait: `__aenter__` waits until the `pre_warm` sessions are
                open, raising if one cannot open (the default); `False` opens them
                in the background instead, where a failed open is retried with a
                backoff and not raised; a checkout that finds none ready dials
                for itself and raises what that dial does.
            auto_resume: When a server that stores sessions drains one, open a
                new stream, load the state it named into a new session and re-send the
                request it did not run, instead of raising `MontyShutdown`; the
                session's suspension and sleep totals carry over. `MontyShutdown`
                is still raised when the resume fails. An ended stream is
                never resumed: the request may have run.
        """

    async def __aenter__(self) -> Self: ...
    async def __aexit__(self, *args: Any) -> None: ...
    def checkout(
        self,
        *,
        script_name: str = 'main.py',
        import_prelude: bool = True,
        limits: ResourceLimits | None = None,
        type_check: bool = False,
        type_check_stubs: str | None = None,
        type_check_format: TypeCheckFormat | None = None,
        type_check_color: bool = False,
        assert_message_annotations: bool | int = ...,
        print_flush_interval: float | None = None,
        os_policy: OSPolicy | None = None,
        external_modules: Mapping[str, ExternalModule | Callable[[], Awaitable[ExternalModule]]] | None = None,
        ephemeral: bool | None = None,
        profile: str | None = None,
    ) -> AsyncMontySession:
        """
        Prepare a REPL session served by a dedicated remote stream.

        Identical to `AsyncMonty.checkout`, except for `ephemeral` and
        `profile`; the stream is opened by `async with` on the returned
        session.

        Arguments:
            ephemeral: Whether a server that stores sessions may store this one.
                `True` means the server never stores it on its own and it gets
                no `session_id`; `False` asks for it to be stored; `None` takes
                the server's default. Servers that store nothing ignore it.
            profile: The server-defined profile to run the session under;
                Logfire Agent Sandboxes takes the UUID it generates for a
                profile, which selects the volumes the session mounts. `None`
                takes the server's default. Sent to the server as-is; the
                `monty` worker itself ignores it.
        """

@deprecated('`AsyncMontyWebsocket` is the former name of `AsyncMontyRemote`; use that instead.')
@final
class AsyncMontyWebsocket(AsyncMontyRemote):  # type: ignore[misc]
    """The former name of `AsyncMontyRemote`, which it is at runtime; deprecated."""

@final
class AsyncMontySession:
    """
    A REPL session running in a dedicated `monty` worker, local or remote.

    Obtained from `AsyncMonty.checkout()` or `AsyncMontyRemote.checkout()`
    and used as an async context manager. Session state (globals, functions) persists across
    `feed_run` calls within the session. Entering an active session a second time raises `RuntimeError`.
    Reusing the context manager after exit starts a fresh session with its own host objects and module cache.
    """

    async def __aenter__(self) -> Self: ...
    async def __aexit__(self, *args: Any) -> None: ...
    async def feed_run(
        self,
        code: str,
        *,
        inputs: dict[str, Any] | None = None,
        external_lookup: dict[str, Any] | None = None,
        print_callback: Callable[[Literal['stdout', 'stderr'], str], None]
        | CollectStreams
        | CollectString
        | None = None,
        mount: MountDir | list[MountDir] | None = None,
        cwd: str | None = None,
        os: OsHandler | None = None,
        skip_type_check: bool = False,
    ) -> Any:
        """
        Execute one snippet in the worker and return its result.

        Synchronous callbacks run inline in the awaiting task and can change its
        context variables. Host coroutine functions inherit that context in separate
        tasks. Print callbacks must be synchronous; blocking callback code blocks
        the event loop.
        See `MontySession.feed_run` for the shared error types.

        With tracing enabled, callback telemetry is parented to the execution span
        for prints or to the corresponding host-call span for other callbacks.

        Arguments:
            code: The Python snippet to execute; its trailing expression value
                (if any) is converted to a Python object and returned.
            inputs: Values eagerly bound as globals before the snippet runs —
                every entry is converted and bound once, whether or not it is
                referenced. An object appearing under two names, or twice
                inside one value, is one sandbox object; a cyclic value
                raises `ValueError`.
            external_lookup: Host values resolving names the snippet leaves
                undefined, lazily and on demand: a callable entry (sync or a
                coroutine function) becomes a host function the sandbox can call,
                any other value is converted and returned directly when the name
                is read, and an absent name raises `NameError`. The lazy
                counterpart to `inputs`; a name present in both is served by the
                eager `inputs` binding.
            print_callback: Receives the sandbox's `print()` output as
                `(stream, text)`, or a `CollectStreams` / `CollectString`
                collector. Defaults to the host process stdout/stderr.
            mount: Host directories mounted into the sandbox for this feed.
                Serviced by the pool on the host side — `'overlay'` writes
                live in the pool's per-feed mount table and are discarded when
                the feed ends.
            cwd: Switches the sandbox's working directory before this feed,
                an absolute virtual path. The directory persists across the
                session's feeds, including any `os.chdir()`, so `None` keeps
                the current one; the session's first feed defaults to its
                first mount's virtual path, or `/` without mounts.
                `os.getcwd()` reports it and relative paths resolve against
                it before reaching a mount or the `os` handler.
            os: Fallback handler for OS calls (e.g. filesystem access) not
                covered by a mount — an `OsHandler` such as an `AbstractOS`
                instance, called with keyword arguments.
            skip_type_check: Skip type checking for this feed even when the
                session was checked out with `type_check=True`.
        """

    async def feed_start(
        self,
        code: str,
        *,
        inputs: dict[str, Any] | None = None,
        external_lookup: dict[str, Any] | None = None,
        print_callback: PrintCallback | None = None,
        mount: MountDir | list[MountDir] | None = None,
        cwd: str | None = None,
        os: OsHandler | None = None,
        skip_type_check: bool = False,
    ) -> AsyncSnapshot:
        """
        Async counterpart of `MontySession.feed_start`: resolves to a snapshot
        (whose `resume(...)` / `resume_auto()` is awaitable) or a
        `MontyComplete`.

        As in the sync version, `external_lookup` and `os` are captured for
        `await snapshot.resume_auto()` rather than consulted during this
        initial drive. A coroutine external answered by `resume_auto()` is awaited
        directly when the snapshot's `allow_eager_await` is true; otherwise it
        is awaited concurrently and yields an `AsyncFutureSnapshot` whose
        `resume_auto()` settles the pending coroutines.

        Arguments:
            code: The Python snippet to execute; its trailing expression value
                (if any) is the `MontyComplete.output` when the feed completes.
            inputs: Values eagerly bound as globals before the snippet runs —
                every entry is converted and bound once, whether or not it is
                referenced. An object appearing under two names, or twice
                inside one value, is one sandbox object; a cyclic value
                raises `ValueError`.
            external_lookup: Host functions and values, by name, that
                `resume_auto()` resolves external calls and undefined names
                against (as in `feed_run`). Callables may be coroutine
                functions. Captured for `resume_auto()`; not used by a plain
                `resume(...)`.
            print_callback: Receives the sandbox's `print()` output as
                `(stream, text)`, or a `CollectStreams` / `CollectString`
                collector. Defaults to the host process stdout/stderr.
            mount: Host directories mounted into the sandbox for the whole feed
                (there is no `mount=` on `resume`). `'overlay'` writes live in
                the pool's per-feed mount table and are discarded when the feed
                ends.
            cwd: The sandbox's working directory for the whole feed (there is
                no `cwd=` on `resume`); see `feed_run`. A dump taken mid-feed
                carries it, so `load_snapshot` needs none.
            os: Fallback handler for OS calls not covered by a mount — an
                `OsHandler` such as an `AbstractOS` instance. Consulted only by
                `resume_auto()` — `feed_start` always surfaces OS calls as
                snapshots.
            skip_type_check: Skip type checking for this feed even when the
                session was checked out with `type_check=True`.
        """

    async def load_session(self, state: bytes) -> None:
        """
        Async counterpart of `MontySession.load_session`: restore a session between feeds.

        The snapshot trust requirements of `MontySession.load_session` also apply here.

        Against a server that stores sessions, `state` may be an ID: a
        `session_id` loads the state as of that session's last park, and an ID
        returned by `dump()` loads the state dumped. Loading either always
        starts a new session, with its own `session_id`; the record is unchanged
        and the session that wrote it is never resumed in place, so loading one
        ID twice gives two independent sessions. A server that stores nothing
        raises `MontyRuntimeError`; the session stays usable.
        """

    async def load_snapshot(
        self,
        state: bytes,
        *,
        mount: MountDir | list[MountDir] | None = None,
        print_callback: PrintCallback | None = None,
        external_lookup: dict[str, Any] | None = None,
        os: OsHandler | None = None,
    ) -> AsyncSnapshot:
        """
        Async counterpart of `MontySession.load_snapshot`.
        The snapshot trust requirements of `MontySession.load_session` also apply here.

        Restore a snapshot generated while a block of code is running (e.g.
        after `feed_start`) and return the re-announced snapshot to resume.

        Arguments:
            state: Bytes from `snapshot.dump()`, or an ID as in `load_session`.
            mount: The suspended feed's mounts, as on `MontySession.load_snapshot`.
            print_callback: Receives the resumed feed's `print()` output.
            external_lookup: Captured for `resume_auto()`, with the same
                restored-snapshot caveats as the sync method: host state is not
                in the dump, so pass it again, and a restored `FutureSnapshot`
                cannot be driven with `resume_auto()` — its pending coroutines
                are gone.
            os: Captured for `resume_auto()`, as above.
        """

    async def dump(self) -> bytes:
        """
        Serialize the worker's session state (idle or suspended) to opaque
        bytes using monty's existing dump format. The session stays usable.

        A server that stores sessions instead writes the state to a record that
        never changes and returns that record's ID, which `load_session` /
        `load_snapshot` start new sessions from. The session continues under
        its existing `session_id`. A server that stores nothing raises
        `MontyRuntimeError`; the session stays usable.
        """

    async def install_dependencies(self, requirements: list[str]) -> None:
        """
        Async counterpart of `MontySession.install_dependencies`: install
        third-party packages into the session (off the event loop) so later
        `feed_run` calls can import them. Session-scoped and repeatable; an
        empty list is a no-op.

        Only supported by an embedded-CPython worker. Against the pure-Monty
        sandbox worker, or on a `uv` install failure, raises
        `MontyRuntimeError`; the session stays usable. PEP 723 inline
        dependencies are installed automatically on `feed_run`.
        """

    @property
    def worker_pid(self) -> int | None:
        """OS process id of this session's worker (diagnostics/tests).

        `None` when no worker is attached or a turn is currently in flight
        on another thread (the getter never blocks on a running turn).
        """

    async def get_session_id(self) -> bytes | None:
        """The opaque ID a server that stores sessions gave this session.

        Pass it to `load_session` / `load_snapshot` to start a new session from
        the state as of this one's last park, from any process. `None` for local
        workers, ephemeral sessions and servers that store nothing.

        Opens the session if no request has yet, which costs one round trip and
        raises what that request would on a refused configuration. Waits for a
        running turn, and after the session exits returns the last ID seen.
        Raises `RuntimeError` before the session is entered.
        """

    @property
    @deprecated('`session_id` is `None` until the first request opens the session; use `await get_session_id()`.')
    def session_id(self) -> bytes | None:
        """Deprecated: use `get_session_id()`.

        The ID as last seen, which is `None` until the session's first request
        (`feed_run`, `feed_start`, `load_*`, ...) opens it.
        """

@final
class MontyComplete:
    """The result of a completed `feed_start` execution."""

    @property
    def output(self) -> Any:
        """The final value, converted to a Python object on each access."""

    def __repr__(self) -> str: ...

@final
class FunctionSnapshot:
    """A paused execution waiting for an external function or OS call result.

    For OS calls `is_os_function` is `True` and `function_name` is the
    `OsFunction` name; resume with a value, an exception, or
    `resume_not_handled()`.
    """

    @property
    def allow_eager_await(self) -> bool:
        """Whether the worker permits eager coroutine resolution at this call.

        True for a host function or `asyncio.sleep` awaited at once while no other
        sandbox task can run, so a coroutine answer is awaited in place rather than
        surfacing as a future snapshot.
        """

    @property
    def script_name(self) -> str: ...
    @property
    def position(self) -> SourceRange:
        """The call expression that suspended execution."""
    @property
    def is_os_function(self) -> bool: ...
    @property
    def object_id(self) -> uuid.UUID | None:
        """Session uuid of the routed receiver — a host class instance sent
        via `ClassInstance`, or a host class sent via `ClassType` (a
        classmethod call, or construction, which arrives as `__call__`);
        `None` for plain external functions and OS calls. The receiver is not
        included in `args`."""

    @property
    def function_name(self) -> str | OsFunction: ...
    @property
    def call_id(self) -> int: ...
    @property
    def args(self) -> tuple[Any, ...]: ...
    @property
    def kwargs(self) -> dict[str, Any]: ...
    def trace_context(self) -> Context:
        """Return the suspension's OTel context, without activating it or resuming.

        Preserves context entries captured at `feed_start` / `load_snapshot`. Without Monty tracing,
        its span is the one a remote server named for the suspension, else the captured context is
        returned unchanged. Raises `ImportError` without `opentelemetry-api`
        or `RuntimeError` after resume. Previously returned contexts do not keep the span open.
        """

    def resume(self, result: ExternalResult) -> SyncSnapshot:
        """Resume with the call's result; resumes at most once.

        Answers only this call: the result is passed straight through, and
        neither the feed's mounts nor the captured `os=` are consulted. Use
        `resume_auto()` for those.
        """

    def resume_not_handled(self) -> SyncSnapshot:
        """Resume an OS-call snapshot with monty's default unhandled behaviour."""

    def resume_auto(self) -> SyncSnapshot:
        """Answer this call automatically, then return the next snapshot (or
        `MontyComplete`). Resumes at most once.

        Imports and stub requests use the session's `external_modules`. Other OS calls
        try mounts, then `os`, then Monty's unhandled default. External calls use
        `external_lookup`; missing names raise `NameError`. Coroutine results raise
        `RuntimeError`; use `AsyncMonty` for async externals."""

    def abort(self) -> None:
        """End the feed at this suspension. The session keeps changes made so far.

        The type checker omits the aborted snippet from later checks.
        No more sandbox code runs, including `except` and `finally` blocks.
        This consumes the snapshot. Host operations already started may still finish.
        Awaiting an unresolved host future from the aborted feed raises `RuntimeError` in a later feed.
        """

    def dump(self) -> bytes:
        """Serialize the suspended worker for `MontySession.load_snapshot`. Raises `RuntimeError` if the session is busy."""

    def __repr__(self) -> str: ...

@final
class NameLookupSnapshot:
    """A paused execution waiting for the value of an undefined name, or —
    when `object_id` is set — a lazy attribute lookup on a host-backed object
    (a `ClassInstance` instance, or a `ClassType` class)."""

    @property
    def script_name(self) -> str: ...
    @property
    def position(self) -> SourceRange:
        """The name, or the attribute access, that suspended execution."""
    @property
    def variable_name(self) -> str: ...
    @property
    def object_id(self) -> uuid.UUID | None:
        """Session uuid of the receiver for a lazy attribute lookup; `None`
        for a plain undefined-name lookup. An omitted-`value` resume raises
        `AttributeError` (not `NameError`) for attribute lookups."""
    def trace_context(self) -> Context:
        """As `FunctionSnapshot.trace_context`, for this name lookup."""

    def resume(self, *, value: Any = ...) -> SyncSnapshot:
        """Resume by binding the name to `value` (any value, including `None`), or
        omit `value` to leave the name undefined — the sandbox then raises
        `NameError`, or `AttributeError` when `object_id` is set (a lazy
        attribute lookup on a host-backed object)."""

    def resume_auto(self) -> SyncSnapshot:
        """Answer this name lookup automatically, then return the next snapshot
        (or `MontyComplete`). A plain lookup resolves from the captured
        `external_lookup=` (an absent name raises `NameError` in the sandbox);
        an `object_id` lookup resolves through the sending wrapper's
        `lazy_attrs` policy (a denied or absent attribute raises
        `AttributeError`; any other exception raised while serving it, or a
        value that cannot be converted, is raised inside the sandbox)."""

    def abort(self) -> None:
        """End the feed and keep session changes, as for `FunctionSnapshot.abort`."""

    def dump(self) -> bytes:
        """Serialize the suspended worker as for `FunctionSnapshot.dump`."""

    def __repr__(self) -> str: ...

@final
class FutureSnapshot:
    """A paused execution where every sandbox task is blocked on external futures."""

    @property
    def script_name(self) -> str: ...
    @property
    def position(self) -> SourceRange:
        """The `await` the main task is blocked on."""
    @property
    def pending_call_ids(self) -> list[int]: ...
    def trace_context(self) -> Context:
        """As `FunctionSnapshot.trace_context`, for this future-resolution suspension."""

    def resume(self, results: dict[int, ExternalSettledResult]) -> SyncSnapshot:
        """Resume with settled results for one or more pending futures (by
        `call_id`); a future cannot resolve to another `future`."""

    def resume_auto(self) -> NoReturn:
        """Always raises `RuntimeError`: a sync session cannot drive coroutine
        externals. Resolve the pending futures manually with `resume({...})`, or
        use `AsyncMonty`. Does not consume the snapshot."""

    def abort(self) -> None:
        """End the feed and keep session changes, as for `FunctionSnapshot.abort`."""

    def dump(self) -> bytes:
        """Serialize the suspended worker as for `FunctionSnapshot.dump`."""

    def __repr__(self) -> str: ...

@final
class AsyncFunctionSnapshot:
    """Async sibling of `FunctionSnapshot`. Resume and abort claim it when the coroutine starts."""

    @property
    def allow_eager_await(self) -> bool:
        """Whether `resume_auto` may await a coroutine directly at this call."""

    @property
    def script_name(self) -> str: ...
    @property
    def position(self) -> SourceRange:
        """As `FunctionSnapshot.position`: the call expression."""
    @property
    def is_os_function(self) -> bool: ...
    @property
    def object_id(self) -> uuid.UUID | None:
        """As `FunctionSnapshot.object_id`: the routed receiver's session uuid."""

    @property
    def function_name(self) -> str | OsFunction: ...
    @property
    def call_id(self) -> int: ...
    @property
    def args(self) -> tuple[Any, ...]: ...
    @property
    def kwargs(self) -> dict[str, Any]: ...
    def trace_context(self) -> Context:
        """As `FunctionSnapshot.trace_context`; returns a context, not an awaitable."""

    async def resume(self, result: ExternalResult) -> AsyncSnapshot: ...
    async def resume_not_handled(self) -> AsyncSnapshot: ...
    async def resume_auto(self) -> AsyncSnapshot:
        """Awaits eligible coroutine calls directly. Other coroutines are spawned
        and later settled by `AsyncFutureSnapshot.resume_auto`."""

    async def abort(self) -> None:
        """End the feed as `FunctionSnapshot.abort` does. The coroutine claims the snapshot when it starts.

        Cancelling while waiting for the session releases the claim.
        """

    def dump(self) -> bytes:
        """Serialize the suspended worker. Raises `RuntimeError` if the session is busy."""

    def __repr__(self) -> str: ...

@final
class AsyncNameLookupSnapshot:
    """Async sibling of `NameLookupSnapshot`. Resume and abort claim it when the coroutine starts."""

    @property
    def script_name(self) -> str: ...
    @property
    def position(self) -> SourceRange:
        """As `NameLookupSnapshot.position`: the name or attribute access."""
    @property
    def variable_name(self) -> str: ...
    @property
    def object_id(self) -> uuid.UUID | None:
        """As `NameLookupSnapshot.object_id`: the host object a lazy attribute is read from."""

    def trace_context(self) -> Context:
        """As `FunctionSnapshot.trace_context`; returns a context, not an awaitable."""

    async def resume(self, *, value: Any = ...) -> AsyncSnapshot: ...
    async def resume_auto(self) -> AsyncSnapshot:
        """Async sibling of `NameLookupSnapshot.resume_auto`."""

    async def abort(self) -> None:
        """End the feed as for `AsyncFunctionSnapshot.abort`."""

    def dump(self) -> bytes:
        """Serialize the suspended worker as for `AsyncFunctionSnapshot.dump`."""

    def __repr__(self) -> str: ...

@final
class AsyncFutureSnapshot:
    """Async sibling of `FutureSnapshot`. Resume and abort claim it when the coroutine starts."""

    @property
    def script_name(self) -> str: ...
    @property
    def position(self) -> SourceRange:
        """As `FutureSnapshot.position`: the main task's `await`."""
    @property
    def pending_call_ids(self) -> list[int]: ...
    def trace_context(self) -> Context:
        """As `FunctionSnapshot.trace_context`; returns a context, not an awaitable."""

    async def resume(self, results: dict[int, ExternalSettledResult]) -> AsyncSnapshot: ...
    async def resume_auto(self) -> AsyncSnapshot:
        """Wait for one or more coroutine externals spawned by earlier
        `resume_auto` calls to settle, deliver them, and return the next
        snapshot. Raises if there are no pending coroutines to await (e.g. a
        snapshot restored via `load_snapshot`) without consuming the snapshot;
        resolve it manually with `resume({call_id: ...})`."""

    async def abort(self) -> None:
        """End the feed as for `AsyncFunctionSnapshot.abort`."""

    def dump(self) -> bytes:
        """Serialize the suspended worker as for `AsyncFunctionSnapshot.dump`."""

    def __repr__(self) -> str: ...
