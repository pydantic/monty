---
description: "How Python's open() works in Monty: supported modes, arguments and file methods, no live host file descriptors, and other differences from CPython."
---

# `open()` and file objects

Monty's `open()` builtin returns a file wrapper supporting a subset of
CPython's file API. The list below tracks every known difference from CPython.

These limitations also apply to `pathlib.Path.open()`; see [Path.open()](#pathopen) for additional differences.

## No live host file descriptors

Monty does not keep a file descriptor open between host calls.
Other processes can observe partial writes, and changes to the file can affect later operations.
A later operation can fail if the file was removed or its permissions changed after `open()` succeeded.

## Mode strings

- Update modes other than binary write/update modes are rejected at
    parse time with `ValueError: update modes ('+') are not yet supported`.
    Accepted spellings such as `w+b`, `wb+` and `+bw` normalize to `wb+`.
- Exclusive creation mode (`x`) raises `ValueError: exclusive creation mode is not supported`.
- The mode string is normalized to a canonical form at parse time
    (`'rt'` → `'r'`, `'br'` → `'rb'`); the original raw input is not
    preserved, and `file.mode` reports the canonical form. For *text* modes
    this diverges from CPython, whose `TextIOWrapper` preserves the string
    as passed: `open(p, 'rt').mode` is `'rt'` in CPython but `'r'` in Monty.
    Binary modes match, because CPython's buffered classes normalize too
    (`open(p, 'br').mode` is `'rb'` in both).

## `open()` arguments

Only `file`, `mode` and `newline` are honored. The other five arguments
(`buffering`, `encoding`, `errors`, `closefd`, `opener`) must be
at their CPython defaults; passing any non-default value raises
`TypeError: '<name>' argument is not yet supported`.

Two exceptions:

- `encoding="utf-8"` (any case, also `"utf8"`) is accepted as a documented
    no-op because Monty already uses UTF-8 for all text I/O.
- `encoding="locale"` also reads UTF-8 in Monty; CPython uses the host's locale encoding.
- A wrong *type* for `encoding`/`errors`/`newline` (e.g. `encoding=123`)
    raises a typed `TypeError: open() argument '<name>' must be str or None, not <type>` rather than the generic "not
    yet supported" message.

Bytes paths are accepted but decoded as **strict** UTF-8, not via CPython's
`os.fsdecode` / PEP 383 `surrogateescape` behavior. A non-UTF-8 bytes path
raises `UnicodeDecodeError: can't decode bytes path as UTF-8`.

### `newline`

- `newline=None` writes `\n` unchanged on every host, because the sandbox's `os.linesep` is `\n`.
    CPython on Windows writes `\r\n`.
- Universal-newline translation (`newline=None`) is applied once, when the file's content is loaded, so text-mode
    `tell()` and `seek()` positions count translated characters.
    CPython's opaque cookies are byte-based either way (see below).
- The `newlines` attribute is missing.

## File object surface

The returned object is one of `TextIOWrapper`, `BufferedReader`,
`BufferedWriter`, or `BufferedRandom` depending on mode. The supported
methods and attributes are:

- `read()` / `read(-1)` — read everything remaining from the current
    position. On the first call this performs a full-file OS read into a
    heap-resident buffer; subsequent reads slice the buffer in pure Monty.
- `read(N)` / `read(None)` — read up to N chars (text) or bytes (binary)
    from the current position, or everything remaining for `None`. Same
    backing buffer as `read()`.
- `readline()` — one line from the shared buffer; `''`/`b''` at EOF.
- `readlines()` — a `list` of all remaining lines.
- `__iter__()` / `__next__()` — iterates the remaining lines. Loading an unread file requires a consumer that can suspend.
- `tell()` — current position. **Text-mode divergence**: returns a
    char-index, not CPython's opaque byte cookie. Round-trips through
    `seek()` correctly.
- `seek(offset, whence=0)` — reposition within the buffer for readable
    files (loading it on demand), or within tracked logical write state for
    write-only files. Returns the new absolute position.
- `write(data)` — positional binary writes, text writes, or appends according to mode.
- `close()`, `flush()`, `readable()`, `writable()`, `seekable()`.
- `__enter__()` / `__exit__()` — `with open(...) as f:` works; see
    [with.md](with.md) for the shared protocol divergences.
- `name`, `mode`, `closed` attributes.
- `encoding` attribute on text files (always `"utf-8"`).

`open('data.txt').name` is `'data.txt'`, matching the supplied filename rather than the absolute path sent to the host.
Bytes filenames remain bytes, and `Path.open()` uses the path's string spelling.
Subsequent reads and writes still target the file opened originally, even after `os.chdir()`.

Everything else raises `AttributeError`, including: `truncate()`,
`fileno()`, `isatty()`, `detach()`, `buffer`, `raw` and `newlines`.

## Behavioural divergences

- Reads, iteration and `seek()` load the whole file on first use, even for `read(1)`.
    The buffered file counts against `max_memory`.
    A write through the same file object invalidates its buffer, including when the host raises an error.
    Modifications through other handles or external tools do not invalidate it.
- Writing bytes after seeking past the end of a `wb` or `w+b` file raises
    `NotImplementedError: writing past the end of a file is not supported`; CPython fills the gap with zero bytes.
    The host also refuses such writes, so it holds if the sandbox's view of the file length is stale.
- A failed binary write keeps the previous logical cursor because the host did not return a count.
    It can still change the file on storage.
    A subsequent seek from EOF in `wb` refreshes the file length with a host stat call;
    readable files reload their buffer as usual.
- Synchronous consumers of an unread file (`enumerate(f)`, `zip(f, …)`, `sorted(f)`, `''.join(f)`, …)
    cannot issue its host load.
    They raise `NotImplementedError: iterating an unread _io.TextIOWrapper cannot suspend in this synchronous context; call seek(0) first to load it`
    (`_io.BufferedReader` in binary mode).
    This also applies when they consume the file through `map` or `filter`.
    Use `next(f)`, `f.__next__()`, a `for` loop, a comprehension, or a [collection constructor that accepts lines](iter.md),
    such as `list(f)`, `tuple(f)`, `set(f)`, `frozenset(f)`, `collections.deque(f)`, or `collections.Counter(f)`.
    To use a synchronous consumer, load the buffer first with a read or `seek()`.
- `close()` releases the cached buffer (matching CPython), returning its memory
    when no other value, such as `data = f.read()`, retains it.
- Reading a closed file always raises `ValueError: I/O operation on closed file.`,
    CPython's text-mode wording; CPython's binary files say `read of closed file`.
- File I/O is rejected inside callbacks the interpreter evaluates in a
    synchronous context that cannot suspend to the host — the `key` of
    `sorted()`/`list.sort()`/`min()`/`max()`, `map` or `filter` callbacks driven by a synchronous consumer
    (such as `sorted(filter(...))`),
    `iter(callable, sentinel)`, `defaultdict`'s `default_factory`, and dunder
    methods that cannot suspend (see [classes.md](classes.md)).
    The first read that needs the host raises
    `NotImplementedError: OS function 'Path.read_text' cannot suspend in this synchronous context` where CPython
    would simply read.
- A read that *fails* in the host leaves the file in a retry-safe state:
    `pending_read` is cleared, the buffer stays empty, and `eof` is not
    flipped. A user-caught exception followed by a retry will re-attempt
    the OS load. This applies uniformly to bare `read()`, sized `read(N)`,
    `readline()`, `readlines()`, and `seek()`, and matches CPython.
- `seekable()` returns `True` for all open Monty file wrappers, matching
    regular CPython files.
- Text-mode `tell()` returns a **char index** rather than CPython's opaque
    byte cookie. Round-trips through `seek()` work correctly (`pos = tell(); seek(pos)` resumes the same position) but
    the raw integer differs from
    what CPython returns for non-ASCII content.
- Text-mode `seek(N)` accepts any non-negative char-index. CPython
    restricts `TextIOWrapper.seek` to `seek(0)`, `seek(0, 2)`, and cookies
    from `tell()`. Monty is more permissive here.
- `seek(-1)` raises `OSError("[Errno 22] Invalid argument")` matching
    CPython's `BufferedReader.seek`. CPython's `TextIOWrapper` raises
    `ValueError("negative seek position -1")` instead; Monty uses the
    binary-mode message in both modes.
- `seek(0, 99)` raises `ValueError("whence value 99 unsupported")`
    matching CPython's `BufferedReader`. CPython's `TextIOWrapper` uses a
    different `"invalid whence ..."` message; Monty does not.
- `read(N)` accepts only int or `None`. The `TypeError` message differs
    from CPython (CPython: `"argument should be integer or None, not 'str'"`;
    Monty: `"'str' object cannot be interpreted as an integer"`).
- Write-only text `seek()`/`tell()` maintain logical position state, but text writes append after open.
    Seeking backwards and then writing text does not overwrite at that offset.
- `readline(size)` and `readlines(hint)` are zero-argument only; passing
    a size/hint argument raises `TypeError`. CPython accepts both and uses
    them to cap the returned bytes/chars.
- In binary mode, `write()` accepts only `bytes` and `bytearray`. Other arguments raise
    `TypeError: a bytes-like object is required, not '<type>'`. CPython also accepts other buffer objects,
    including `memoryview` and `array.array`.
- Text reads decode the whole file as UTF-8 with no error handlers; newline handling
    follows the `newline` argument (see above).
- `io.UnsupportedOperation` (raised by `read()` on `'w'` files, `write()`
    on `'r'` files, etc.) inherits from both `OSError` and `ValueError` for
    catch purposes, so `except OSError:` and `except ValueError:` both work as
    in CPython.

## Open-time effects

These match CPython:

- `'r'`/`'rb'` on a missing file raises `FileNotFoundError` at open time.
- `'r'`/`'rb'` on a directory raises `IsADirectoryError` at open time.
- `'w'`/`'wb'` truncates the file immediately, before any write.
- `'w'`/`'wb'` creates a missing file immediately, before any write.
- `'a'`/`'ab'` creates a missing file immediately, preserving any existing
    content.

## Path.open()

`pathlib.Path.open(mode='r', ...)` forwards to the same `OsFunction::Open`
round-trip as `open()` with `self` prepended as the `file` argument, so
all the rules above (mode rejection, kwarg validation, returned wrapper
types, open-time effects) apply identically. The differences:

- CPython's `Path.open()` signature lists only `mode, buffering, encoding, errors, newline` (no `closefd` / `opener`).
    Monty accepts `closefd=True`
    and `opener=None` at their CPython `open()` defaults as documented
    no-ops on this path too, and rejects non-default values with the same
    `"'closefd' argument is not yet supported"` / `"'opener' argument is not yet supported"` `TypeError` as `open()`.
    CPython would instead
    raise `TypeError: open() got an unexpected keyword argument 'closefd'`.
- Passing `file=...` as a keyword (which is meaningless on `Path.open()`
    because `self` already supplies the file) raises Monty's "multiple
    values for argument 'file'" `TypeError` rather than CPython's
    "unexpected keyword argument 'file'". Real callers do not use this.
