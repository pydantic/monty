# `io`

As in CPython, `io` is split in two: the native `_io` provides `StringIO`, `BytesIO`, the file classes `open()`
returns, `BufferedRWPair`, `IncrementalNewlineDecoder`, `open`, `open_code`, `text_encoding`, `DEFAULT_BUFFER_SIZE`, `UnsupportedOperation` and `BlockingIOError`,
and `io` is CPython's `Lib/io.py`, which re-exports them and adds `SEEK_SET` / `SEEK_CUR` / `SEEK_END`
(see [modules.md](modules.md#vendored-cpython-modules)).
`open()` files have their own page, [open.md](open.md).

## Missing names

- `io.py` is patched to drop the `IOBase`, `RawIOBase`, `BufferedIOBase` and `TextIOBase` ABCs and the `Reader`
    and `Writer` protocols, since Monty has no metaclasses or `abc`.
    They raise `AttributeError`, so `isinstance(f, io.TextIOBase)`-style checks fail, and `io.__all__` omits them.
- `FileIO` is missing from both modules, as are `_io`'s `_IOBase`, `_RawIOBase`, `_BufferedIOBase`, `_TextIOBase`
    and `_BytesIOBuffer`.
    Monty holds no host file descriptors, so there are no raw file streams.
- The type checker's stubs omit the same names, except `_io`'s private base classes, which type the stream methods.
- Every import of `_io` builds a fresh module, so `io._io is _io` is `False` (see [modules.md](modules.md)).

## `TextIOWrapper` and the buffered classes

`TextIOWrapper`, `BufferedReader`, `BufferedWriter` and `BufferedRandom` are the types of `open()` files.
`TextIOWrapper(buffer)`, `BufferedReader(raw)`, `BufferedWriter(raw)`, `BufferedRandom(raw)` and
`BufferedRWPair(reader, writer)` wrap another stream: a `BytesIO`, another wrapper, or a Python object with the
methods they call.

- **Not over an `open()` file.** Wrapping one raises `NotImplementedError`, since each of its reads and writes is a
    host call the wrapper cannot wait for; open the file in the mode you need instead.
- **The wrapped stream is called synchronously.** A Python method on it that calls an external function or does host
    I/O raises `NotImplementedError` (see [classes.md](classes.md)).
- **Wrappers nest about a dozen deep.** Each call into the wrapped stream holds one level of Monty's fixed native
    re-entry budget (see [resource_limits.md](resource_limits.md)), so wrapping a stack of 12 wrappers raises
    `RecursionError`, where CPython allows thousands.
- **Writes are not buffered.** Every `write()` reaches the wrapped stream at once, and `flush()` only flushes it,
    where CPython holds writes until `flush()`, `close()` or a full buffer.
    `write_through` and `buffer_size` change nothing.
    A short write by the raw stream is not retried.
- **Collecting a wrapper leaves its stream open.** Monty runs no finalizers, so a wrapper that is no longer
    referenced does not close the stream it wraps, where CPython closes it.
    A `BytesIO` still held after its `TextIOWrapper` is dropped therefore stays open.
- **Raw streams are read with `read()`.** Without `bytearray`, Monty calls `raw.read(n)` and `raw.read()` where
    CPython calls `readinto()` and `readall()`, and asks for exactly the bytes a `read(n)` needs rather than a buffer's
    worth, so a raw stream that only defines `readinto()` fails.
    `readinto()` and `readinto1()` are missing.
- **`TextIOWrapper` reads the rest of its buffer at once.** The first read calls `buffer.read()` and decodes
    everything it returns, where CPython reads chunks of 8192 bytes with `read1()`.
    A decode error therefore reports its position in the whole remainder, and `newlines` covers all of it after the
    first read.
    A buffer whose `read()` returns something other than `bytes` raises
    `TypeError: underlying read() should have returned a bytes-like object, not '{type}'` from `readline()` and
    `read(n)`, where CPython names `read1()`; `read()` raises CPython's `BlockingIOError: Read returned None.` for
    `None`.
- **`TextIOWrapper` encodings:** only UTF-8 and ASCII.
    The other codecs Monty knows (`utf-16`, `utf-32`) raise `NotImplementedError`, and names it does not know
    (`latin-1`) raise `LookupError` (see [encoding.md](encoding.md)).
    `encoding=None` and `encoding='locale'` report `'UTF-8'`, the sandbox's locale encoding, where CPython reports the
    host's.
- **`TextIOWrapper(newline=None)` writes `\n` unchanged on every host**, as `open()` files do, because the sandbox's
    `os.linesep` is `\n` (see [open.md](open.md)); CPython writes `\r\n` on Windows.
- **`TextIOWrapper.tell()`** is the buffer's position less the encoded length of the text not yet returned.
    That is CPython's cookie whenever its decoder holds no state, but it is wrong after a decode that substituted
    characters (`errors='replace'`).
    `seek()` takes only an `int` cookie, where CPython also accepts a `float`.
- **Some methods are call-only.** The wrappers share their classes with `open()` files, so only the methods those
    files have (`read`, `readline`, `readlines`, `write`, `flush`, `close`, `tell`, `seek`, `readable`, `writable`
    and `seekable`) can be read as values (`f = w.read`) or called through the class (`io.TextIOWrapper.read(w)`).
    The others (`peek`, `read1`, `detach`, `truncate`, `writelines`, `isatty` and `fileno`) work only as direct
    calls such as `w.peek()`; reading one raises `AttributeError`.
    `BufferedRWPair` has no such methods, so every one of its methods is call-only.
- **Missing:** `TextIOWrapper.reconfigure()`.

## `IncrementalNewlineDecoder`

- The `decoder` argument must be `None`; any other value raises `NotImplementedError`, since there is no `codecs`
    module to supply one.
    `decode()` therefore takes `str`, and `errors` is ignored.

## `StringIO` and `BytesIO`

- **No subclasses.** `class S(io.StringIO)` raises `TypeError`, as for every native base (see [classes.md](classes.md)).
- **No instance attributes.** `s.x = 1` raises
    `AttributeError: '_io.StringIO' object has no attribute 'x' and no __dict__ for setting new attributes`;
    CPython's instances have a `__dict__`.
- **Missing methods:** `BytesIO.getbuffer()`, `readinto()`, `readinto1()`, `__getstate__()` and `__setstate__()`.
    Monty has no `bytearray` or `memoryview` for the first three to use.
    `copy.copy()` and `copy.deepcopy()` work without the last two.
- **`BytesIO` takes only `bytes`.** The constructor, `write()` and `writelines()` reject `bytearray` and
    `memoryview`, which Monty does not have.

## Streams as file arguments

`json.load()`, `json.dump()`, `csv.reader()`, `csv.writer()`, `csv.DictReader()`, `csv.DictWriter()` and
`print(file=...)` take a text stream (`StringIO` or `TextIOWrapper`) and call its `read()` or `write()` as CPython
does.
Of the binary streams (`BytesIO` and the buffered streams), only `json.load()` can use one: the writers pass `str`
to its `write()`, which raises `TypeError`, and the CSV readers raise `csv.Error` on its `bytes` lines, both as in
CPython.
`json.dump()` makes fewer `write()` calls than CPython, writing the whole document once (see [json.md](json.md)).
A stream's `write()` returns the length written, so the visible result is the same.

## `text_encoding()` and `open_code()`

- `io.text_encoding(None)` returns `'locale'`, as CPython does outside UTF-8 mode.
    `open()` accepts `encoding='locale'` and reads it as UTF-8, the sandbox's only encoding
    (see [open.md](open.md)).
- `io.open_code(path)` is `open(path, 'rb')`; there is no `PyFile_SetOpenCodeHook` to change it.

## `BlockingIOError`

- Nothing in Monty raises it, since there are no non-blocking streams.
- Its constructor accepts at most one string, like every exception constructor (see
    [exceptions.md](exceptions.md)), so `BlockingIOError(errno, strerror, characters_written)` and the
    `characters_written` attribute are unavailable.
