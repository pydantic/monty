# Standard library modules

Monty provides a fixed set of stdlib modules, plus its own `pydantic` (see [pydantic.md](pydantic.md)),
the one bundled module that is not part of CPython's standard library.
Other imports ask the host, which answers with a [host module](#host-modules) or the module's
[`.py` file](#modules-from-files) from the working directory, and raise `ModuleNotFoundError` if it has neither.
There is no `sys.path` or site-packages.

`os.path` (also importable as `posixpath`) is the only submodule.

Every import of a native module builds a fresh module object; there is no `sys.modules` cache, except for
[vendored CPython modules](#vendored-cpython-modules) and [modules from files](#modules-from-files).
Thus `import math as a; import math as b` leaves `a is not b`, and changes such as `sys.argv.append(...)` do not
survive the next import.
Assigning a native module's attributes raises `AttributeError`, as in `sys.x = 1`.
[Host modules](#host-modules) are module objects too, bound afresh by every import.
The one exception is `random`'s module-level generator, which is session
state: a `random.seed(...)` is still in effect after a later `import random`,
in the next feed, and after a dump (see [random.md](random.md)).

## Modules available

| Module          | See                                   |
| --------------- | ------------------------------------- |
| `_io`           | [io.md](io.md)                        |
| `_operator`     | [hmac](#vendored-cpython-modules)     |
| `annotationlib` | [annotationlib.md](annotationlib.md)  |
| `asyncio`       | [asyncio.md](asyncio.md)              |
| `base64`        | [base64.md](base64.md)                |
| `binascii`      | [base64.md](base64.md)                |
| `bisect`        | [bisect.md](bisect.md)                |
| `builtins`      | [builtins.md](builtins.md)            |
| `collections`   | [collections.md](collections.md)      |
| `colorsys`      | [vendored](#vendored-cpython-modules) |
| `copy`          | [copy.md](copy.md)                    |
| `csv`           | [csv.md](csv.md)                      |
| `dataclasses`   | [dataclasses.md](dataclasses.md)      |
| `datetime`      | [datetime.md](datetime.md)            |
| `decimal`       | [decimal.md](decimal.md)              |
| `difflib`       | [vendored](#vendored-cpython-modules) |
| `errno`         | [errno.md](errno.md)                  |
| `fnmatch`       | [fnmatch.md](fnmatch.md)              |
| `functools`     | [functools.md](functools.md)          |
| `hashlib`       | [hashlib.md](hashlib.md)              |
| `heapq`         | [vendored](#vendored-cpython-modules) |
| `hmac`          | [vendored](#vendored-cpython-modules) |
| `html`          | [vendored](#vendored-cpython-modules) |
| `html.entities` | [vendored](#vendored-cpython-modules) |
| `html.parser`   | [vendored](#vendored-cpython-modules) |
| `io`            | [io.md](io.md)                        |
| `itertools`     | [itertools.md](itertools.md)          |
| `json`          | [json.md](json.md)                    |
| `keyword`       | [vendored](#vendored-cpython-modules) |
| `math`          | [math.md](math.md)                    |
| `operator`      | [vendored](#vendored-cpython-modules) |
| `os`            | [os.md](os.md)                        |
| `os.path`       | [os.md](os.md)                        |
| `pathlib`       | [pathlib.md](pathlib.md)              |
| `posixpath`     | [os.md](os.md)                        |
| `pydantic`      | [pydantic.md](pydantic.md)            |
| `quopri`        | [vendored](#vendored-cpython-modules) |
| `random`        | [random.md](random.md)                |
| `re`            | [re.md](re.md)                        |
| `shlex`         | [vendored](#vendored-cpython-modules) |
| `stat`          | [vendored](#vendored-cpython-modules) |
| `statistics`    | [statistics.md](statistics.md)        |
| `string`        | [string.md](string.md)                |
| `sys`           | [sys.md](sys.md)                      |
| `textwrap`      | [vendored](#vendored-cpython-modules) |
| `this`          | [vendored](#vendored-cpython-modules) |
| `time`          | [time.md](time.md)                    |
| `token`         | [vendored](#vendored-cpython-modules) |
| `tomllib`       | [tomllib.md](tomllib.md)              |
| `types`         | [types.md](types.md)                  |
| `typing`        | [typing.md](typing.md)                |
| `unicodedata`   | [unicodedata.md](unicodedata.md)      |

`collections` is importable and exposes `deque`, `Counter`, `defaultdict`,
and `namedtuple`; `OrderedDict`, `ChainMap`, and the `UserDict` / `UserList`
/ `UserString` wrappers are missing (see [collections.md](collections.md)).

A `gc` module exposing `collect()` / `enable()` / `disable()` is compiled
in only under the `test-hooks` Cargo feature, for Monty's own test suite;
production sandboxes never see it.

## Notable modules NOT available

Common modules that are *not* importable in Monty (non-exhaustive):
`abc`, `argparse`, `array`, `contextlib`,
`ctypes`, `enum`, `fractions`,
`http`, `inspect`,
`logging`, `multiprocessing`, `pickle`, `queue`,
`socket`, `struct`, `subprocess`, `tempfile`, `threading`,
`traceback`, `unittest`, `urllib`, `uuid`, `warnings`, `weakref`,
`zipfile`, `zlib`.

`socket`, `subprocess`, `multiprocessing`, `threading` and `ctypes` are
excluded because they would breach the sandbox. Others (`enum`, `string`)
are unimplemented and may appear over time.

## Modules the type checker resolves but the runtime does not

`abc`, `enum`, `typing_extensions`, `_collections_abc` and `_typeshed` support the vendored
stubs, so their imports pass type checking.
At runtime, the host must provide them or the import raises `ModuleNotFoundError`.
The worker never requests host stubs for vendored typeshed modules: a host-provided `abc` is checked against
typeshed's `abc` declarations.

## Vendored CPython modules

`colorsys`, `difflib`, `heapq`, `hmac`, `html` (with `html.entities`, `html.parser` and their helper `_markupbase`), `io`, `keyword`, `operator`, `quopri`, `shlex`, `stat`, `string`, `textwrap`, `this`, `token` and `types` run Python source
copied from the CPython 3.15 release pinned in `crates/monty/stdlib/vendor.toml`.
See [string.md](string.md) and [types.md](types.md) for their omitted APIs.
They differ from CPython's modules in how they are loaded:

- Each is compiled the first time a session imports it, then cached by name for the rest of the session, like a
    [module from a file](#modules-from-files); a session dump keeps it.
- `__file__` is `<stdlib>/` followed by the file's path under `Lib/` (`<stdlib>/shlex.py`, `<stdlib>/html/parser.py`),
    which is not a path in the sandbox's filesystem, and tracebacks through the module show that name where CPython
    shows its installation path.
- Their globals are those of a [module from a file](#modules-from-files): `__spec__`, `__loader__`, `__cached__`,
    `__builtins__` and `__doc__` are not defined.
- The host is never asked for these names, so neither a host module nor a same-named `.py` file in the working
    directory can shadow them; in CPython a script's directory comes before the standard library on `sys.path`.

`stat` always uses the pure-Python definitions.
The type checker resolves `_stat` for the `stat` stub, but the runtime reserves the name: `import _stat` raises
`ModuleNotFoundError` without consulting the host.
The `stat` stub retains CPython's positional-only signatures, so the checker rejects keyword arguments that the
pure-Python functions accept.

- Its functions are Python functions with Python's argument errors.
- A non-`int` mode raises `TypeError: unsupported operand type(s) for &: 'str' and 'int'`
    (CPython: `'str' object cannot be interpreted as an integer`).
- Negative and oversized modes are masked rather than rejected: `stat.S_ISDIR(-1)` returns `False` where CPython
    raises `OverflowError: can't convert negative value to unsigned int`.
- Platform-specific constants take `stat.py`'s portable values: `S_IFWHT` is `0` and `SF_SETTABLE` is `0xffff0000`,
    where CPython on macOS reports `0o160000` and `0x3fff0000`.

`io` runs over a native `_io`, split on CPython's boundary, but is patched down to `_io`'s re-exports and the
`SEEK_*` constants.
Monty does not implement `abc.ABCMeta`, so the `IOBase`, `RawIOBase`, `BufferedIOBase` and `TextIOBase` ABCs and the
`Reader` and `Writer` protocols are dropped, along with the `_io` names Monty lacks (see [io.md](io.md)).

`shlex.shlex()` with `instream=None` (the default) raises `AttributeError` on the first token read because Monty's
`sys.stdin` is `None` (see [sys.md](sys.md)).

`heapq` always uses the pure-Python definitions; CPython replaces them with its `_heapq` C accelerator.
The type checker resolves `_heapq` for the `heapq` stub, but the runtime reserves the name: `import _heapq` raises
`ModuleNotFoundError` without consulting the host.
The stub retains the accelerator's positional-only signatures, so the checker rejects keyword arguments that the
pure-Python functions accept.

- Its functions are Python functions with Python's argument errors and `repr()`, and accept keyword arguments:
    `heapq.heappush(heap=h, item=1)` works where CPython raises `TypeError: _heapq.heappush() takes no keyword arguments`.

- The heap is not checked to be a `list`: a tuple raises `AttributeError: 'tuple' object has no attribute 'append'`
    from `heappush` (CPython: `TypeError: heappush() argument 1 must be list, not tuple`), and any mutable sequence works.

- Popping an empty heap raises `IndexError: pop from empty list` (CPython: `index out of range`).

- `heapq.merge()` ignores a `__next__` assigned directly to an iterator instance. CPython calls it.

`operator` always uses the pure-Python definitions.
Monty's `_operator` holds only `__doc__` and the `_compare_digest` that `hmac` uses, so `from _operator import *`
in `operator` brings in nothing.
The type checker still resolves every `_operator` name for the `operator` stub, though the runtime lacks them.

- Its functions and the `attrgetter`, `itemgetter` and `methodcaller` classes are Python code with Python's argument
    errors: `operator.add(1)` raises `TypeError: add() missing 1 required positional argument: 'b'` (CPython:
    `add expected 2 arguments, got 1`).
    `repr(operator.add)` is `<function add at 0x...>`, and `operator.invert is operator.inv`.
    The functions also accept keyword arguments: `operator.add(a=1, b=2)` returns `3` (CPython:
    `TypeError: _operator.add() takes no keyword arguments`).
- `operator.concat()` and `operator.iconcat()` check only the left operand is a sequence: with a class defining
    `__getitem__` and `__add__`, `operator.concat(Seq(), 1)` calls `__add__` (CPython:
    `TypeError: 'Seq' object can't be concatenated`).
- `operator.index(1.5)` raises `AttributeError: 'float' object has no attribute '__index__'` (CPython:
    `TypeError: 'float' object cannot be interpreted as an integer`).
- `operator.length_hint()` returns the default for an object without `len()` unless its class defines
    `__length_hint__`, which native iterators do not expose: `operator.length_hint(iter([1, 2, 3]))` is `0` (CPython:
    `3`).
    A non-`int` hint raises `TypeError: __length_hint__ must be integer, not str` (CPython:
    `Hint.__length_hint__() must return an int, not str`), and a negative one raises
    `ValueError: __length_hint__() should return >= 0` (CPython: `Hint.__length_hint__() must return a non-negative int`).
- `operator.indexOf()` uses `enumerate`, which is eager (see [builtins.md](builtins.md)), so it consumes the whole
    iterator before returning and runs until a resource limit on an infinite one.
- Functions that apply an operator dispatch user dunders as the operator does (see [classes.md](classes.md)):
    `operator.iadd()` never calls `__iadd__`, and `operator.truth()` and `operator.not_()` ignore `__bool__`.

Monty patches `operator` because its native types do not expose dunder methods such as `__index__` and `__getitem__`
as attributes:

- `operator.index()` returns `int(a)` for an `int` or `bool` rather than calling `a.__index__()`, and converts a
    `bool` returned by `__index__` to `int` without CPython's `DeprecationWarning`.
- `operator.concat()` and `operator.iconcat()` accept `str`, `bytes`, `list`, `tuple` and classes defining
    `__getitem__`.
    Other native sequences are rejected: `operator.concat(deque([1]), deque([2]))` raises
    `TypeError: 'deque' object can't be concatenated` where CPython returns `deque([1, 2])`.

`quopri.main()`, the `python -m quopri` command line, imports `getopt`, which Monty does not provide, so it raises
`ModuleNotFoundError` unless the host supplies a `getopt` module.

`html.parser.HTMLParser` relies on `re`, so it shares that module's divergences (see [re.md](re.md)).
A start tag left open across about a megabyte of input, such as `<a href='` with no closing quote, raises
`re.PatternError` from the backtracking limit.
Monty ignores `re.ASCII`, so inside `<script>`, `<style>`, `<title>` and the other raw-text elements an end tag whose
name differs only by a non-ASCII case variant is not kept as text: `<style>a</ſtyle>b</style>` reports the data `a`
and `b` and drops `</ſtyle>`, where CPython reports `a</ſtyle>b`.

`difflib` is patched because Monty has no `_colorize` module and no lazy imports.

- `SequenceMatcher[str]` raises `TypeError: type 'SequenceMatcher' is not subscriptable`, since Monty does not look up
    `__class_getitem__` on a class (see [typing.md](typing.md)); the type checker still accepts it.
- `unified_diff(..., color=True)` never adds colour codes, even where CPython would (for example with `FORCE_COLOR`
    set).
- `diff_bytes` raises `NotImplementedError` when an argument holds a non-ASCII byte, because it decodes with the
    `surrogateescape` handler (see [encoding.md](encoding.md)).
- `HtmlDiff.make_file(charset=...)` raises `LookupError` for a charset Monty has no codec for, such as `iso-8859-1`
    (see [encoding.md](encoding.md)).

`hmac` always computes HMACs in Python, as CPython does when it has neither OpenSSL nor HACL\*: a digest named by a
string or a `hashlib` constructor uses `hashlib`'s hash objects, and any other `digestmod` uses the objects it creates.
The runtime reserves `_hashlib` and `_hmac`, so importing either raises `ModuleNotFoundError` without consulting the
host.

- `hmac.compare_digest` is `_operator._compare_digest`, where CPython uses OpenSSL's `_hashlib.compare_digest`, so a
    wrong argument count raises `TypeError: _compare_digest expected 2 arguments, got 1` (CPython:
    `compare_digest expected 2 arguments, got 1`), and keyword arguments raise
    `TypeError: _operator._compare_digest() takes no keyword arguments` (CPython:
    `_hashlib.compare_digest() takes no keyword arguments`).
    Monty's `_operator` module has no other functions.
- Keys must be `bytes`, since Monty has no `bytearray` or `memoryview`.
- `hmac.digest()` with a non-`bytes` key raises `TypeError: key: expected bytes or bytearray, but got 'str'`, where
    CPython hands a digest named by a `str` or a `hashlib` constructor to OpenSSL, which raises
    `TypeError: a bytes-like object is required, not 'str'`.
- A digest object with no `block_size`, or one below 16, makes `hmac` import `warnings`, which Monty does not
    provide, so the call raises `ModuleNotFoundError: No module named 'warnings'` unless the host supplies that
    module.
    CPython warns with `RuntimeWarning` and uses a block size of 64.

## Star imports

`from m import *` binds the names in `m.__all__`, or every name of `m` not starting with `_`, for native, vendored,
host and file modules alike, with these differences from CPython:

- A native module's `__all__` holds only the names of CPython's `__all__` that Monty implements, and is always a
    `list` (CPython's is a tuple for `asyncio`, `datetime`, `hashlib` and `tomllib`), in the order Monty defines them.
    Modules whose CPython counterpart has no `__all__` have none.
    Host modules have no `__all__` (their dunders raise `AttributeError`), so every attribute not starting with `_` is
    bound.
- `__all__` is read in full before the first name is bound, where CPython reads entry `i` just before binding it.
    The difference shows only through a class whose `__getitem__` has side effects, which all happen first, or when
    binding an earlier name fails, which CPython stops at before asking for the later entries.
    That `__getitem__` cannot call external or OS functions; see [classes.md](classes.md).
- At module level, each new name takes a global slot; the 65537th distinct global name raises
    `SyntaxError: too many distinct names in scope; maximum is 65536 per scope`.

## Host modules

Unknown imports request the top-level name through the `import` OS call; `__import__` is undefined.
The same call carries the module's search path, so a host with no module of that name can answer with its
[file](#modules-from-files) instead; an exception the host raises is the import's error.
Dotted imports such as `import a.b.c` request `a`, then read `b` and `c` as successive attributes of a host module.
Bundled modules that are not packages never request host submodules: `import os.x` raises
`ModuleNotFoundError: No module named 'os.x'; 'os' is not a package`.
The host's answer becomes the imported `module` object, with these differences from CPython:

- Dunder attributes, including `m.__name__` and `m.__dict__`, raise `AttributeError`.
- Every `import` requests the module again, including imports inside functions.
    Two imports bind distinct objects: `import m as a; import m as b` leaves `a is not b`.
- Assigning an attribute raises `AttributeError`, as on a bundled module; a function call runs the host's current
    attribute, and the next import binds the module afresh.
- Host exceptions are raised at the `import`.
- Host modules are packages: a missing submodule, or `import m.x` for an attribute `x` that is not a module, raises
    `ModuleNotFoundError: No module named 'm.x'`.
- `from m import x` reads the module's attributes; missing names raise
    `ImportError: cannot import name 'x' from 'm' (unknown location)`.
- Python classes among a module's attrs become host functions: `m.X()` constructs on the host, but
    `isinstance(v, m.X)` raises `TypeError`.
    Wrap a class in `ClassType` to send it as a type.
- Imports with more than 32 dotted components raise `SyntaxError`; `import a.b.c` has three.

With no host or mount to answer, every unknown module raises `ModuleNotFoundError`.
`monty file.py` answers imports from its `--mount` directories only (see [files](#modules-from-files)).

## Modules from files

An `import` the host has no module for runs the module's file, which the host finds on the search path the `import`
call carries: `<dir>/name/__init__.py`, then `<dir>/name.py`, for each directory.
The bindings read each candidate through the `os` handler and the feed's mounts (see
[importing modules](../filesystem.md#importing-modules)).
`FileNotFoundError`, `NotADirectoryError`, `IsADirectoryError` and `PermissionError` (including the answer outside
any mount) move on to the next file; any other error raises at the `import`.
Differences from CPython:

- The working directory at the time of the `import` is the only search location.
    There is no `sys.path`, `PYTHONPATH`, `.pth` file or site-packages.
- Bundled modules are never shadowed: a `json.py` in the working directory is not read by `import json`, where
    CPython would import it.
- An unreadable module file is skipped rather than raising `PermissionError`, so the import raises
    `ModuleNotFoundError` when no later candidate exists.
- Each module the cache lacks costs one `import` call, one suspension against
    [`max_suspensions`](../resource-limits.md#suspensions), however many files the host reads.
- A worker or binding from a release before file imports leaves the search out, so a mixed pairing raises
    `ModuleNotFoundError` for every module file.
- A file module is cached for the session by its dotted name, but there is no `sys.modules` or `importlib`, so nothing
    clears the cache: a file edited after its first import is not read again, even in later feeds or after `os.chdir`,
    and later imports of the name bind the cached module without asking the host.
    A module whose body raises is dropped from the cache, so the next import runs it again.
- Each submodule of a file package is its own `import` call for the dotted name (`pkg.sub`), searching the package's
    `__path__` directories, joined to the working directory.
    Monty reads lists, tuples, and named tuples for `__path__`. CPython also searches other iterable paths.
    Only the first 32 directories of `__path__` are searched; later entries are ignored.
    Relative imports inside a package are supported; see [language.md](language.md#imports) for their differences.
    Directories without an `__init__.py` (namespace packages) are not found.
- Module globals are `__name__`, `__file__`, `__package__` and, for a package, `__path__`; `__spec__`, `__loader__`,
    `__cached__`, `__builtins__` and `__doc__` are not defined.
    `m.__dict__` raises `AttributeError`, and `vars` and `dir` are not implemented (see [builtins.md](builtins.md)).
- Module code looks names up in its globals and the builtins, never on the host: calling a
    [host function](../host-functions.md) by name raises `NameError` unless the importer binds it on the module first,
    as in `helpers.fetch = fetch`.
- A `SyntaxError` in a module file shows the file's frame and line, but `str(exc)` lacks CPython's
    `(name.py, line N)` suffix.
- No bytecode is cached: each session compiles every module it imports.
    The source of an imported module stays allocated for the rest of the session, counted against `max_memory`.
- [Type checking file imports](../type-checking.md#imports-from-mounted-files) uses the working directory at the start
    of the feed and the directory containing each package's `__init__.py` or `__init__.pyi`.
    It checks local stubs, not PEP 561 `-stubs` packages or installed-package metadata.
    It does not follow changes made by `os.chdir()` or assignments to `__path__` in the feed, or discover imports in
    dynamically compiled code.
    A script named `main.py` cannot type-check a mounted `import main` that resolves to `main.py`; use a different script name.
