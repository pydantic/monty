# Limitations

Monty is a sandbox, not a Python implementation aiming for completeness.
It implements enough Python for a model to express what it wants to do, and deliberately stops there.
Everything it does implement is meant to behave exactly like CPython 3.15; everywhere it does not, the divergence is
written down.

This page gives you the shape of the subset.
The other pages in this section are the exhaustive record, one per builtin, module or construct.
They list every known divergence, including the ones that feel obvious, so a behaviour missing from them can be
assumed to match CPython 3.15.
They exist for development and for agents debugging code that runs on Monty; most users need only this page.
For compilation and runtime limits, see [resource limits](../resource-limits.md).

!!! tip

    Turn on [type checking](../type-checking.md) rather than memorising this page.
    Unsupported APIs generally fail before they run; see [the caveats](../type-checking.md#caveats) for the exceptions.

## Language features

**Supported:**

- `def`, `async def`, nested functions, closures, `lambda`
- Generator functions and expressions, `yield`, `yield from` and `send()`; see [generators.md](generators.md)
- `object()` and `object.__new__(object)` for creating sentinels
- Python-defined metaclasses with default construction.
    Custom `__prepare__`, `__new__`, `__init__`, `mro`, and `__call__` hooks and callable factory metaclasses raise
    `NotImplementedError`. See [class limitations](classes.md#inheritance).
- Decorators on functions and classes
- Simple classes: instance methods, `__init__`, `__repr__`/`__str__`, `__eq__`/`__hash__`, `__iter__`/`__next__`,
    `__contains__`, `__index__`, `__int__`/`__float__`, `__abs__`, `__round__`, `__floor__`/`__ceil__`/`__trunc__`,
    `__call__`, `__getitem__`/`__setitem__`/`__delitem__`, unary `+`/`-`/`~`, binary arithmetic and reflected operators,
    class variables, nested classes, multiple inheritance, and `super()` including the zero-argument form
    (see [classes.md](classes.md#inheritance))
- `@dataclass`, with the `eq=` and `frozen=` options only (every other option raises `NotImplementedError`),
    `field()` (with `default=...` / `default_factory=...`) and `__post_init__`, but no `fields()` or `asdict()`, plus host
    class instances passed in and out (and host classes the sandbox may instantiate when granted)
- List, dict and set comprehensions
- `try` / `except` / `else` / `finally`, `raise ... from ...`
- `IOError` and `EnvironmentError` as aliases of `OSError`; see [exceptions.md](exceptions.md) for the supported exception classes and constructor limitations.
- `del` on names, attributes, subscripts, and groups of targets
- `for`, `while`, `if` / `elif` / `else`, `break`, `continue`, `pass`, `assert`, `global`, `nonlocal`, `return`
- Descriptors, `property`, `classmethod`, `staticmethod`, and decorators on methods
- `with` statements, for files and for classes implementing `__enter__` / `__exit__`;
    `contextlib.contextmanager`, `contextlib.asynccontextmanager` and `contextlib.closing`
- Binary write/update files (`open(path, 'w+b')`); other update modes remain unsupported.
    See [open.md](open.md) for file buffering and method limitations.
- `match` statements with every PEP 634 pattern kind and guards, see [match.md](match.md)
- f-strings (including the `=` debug form), `str.format()`, `str.format_map()` and `format()`, with `!r` / `!s` / `!a` conversions,
    format specs and nested replacement fields
- `async` / `await`, and `asyncio.run` / `asyncio.gather` / `asyncio.sleep` / `asyncio.wait` / `asyncio.create_task`,
    `asyncio.TaskGroup` and `asyncio.Queue`
- `import x`, `import x.y`, `from x import y, z as w`, `from x import *` (see
    [modules.md](modules.md#star-imports)); a module the sandbox does not have is requested from the host,
    see [modules.md](modules.md#host-modules), which may answer with the module's `.py` file from the working
    directory instead, see [modules from files](modules.md#modules-from-files).
    Modules in a file package can use [relative imports](language.md#imports), such as `from . import sibling`.
- Starred unpacking in displays, assignments and calls
- Runtime generic aliases (`list[int]`) and `|` unions (`int | None`), see [typing.md](typing.md)

**Rejected at parse time**, with `NotImplementedError` before any code runs:

- `try*` / `except*` exception groups
- PEP 695 `type` aliases
- `async for` and async comprehensions
- t-strings
- Python 3.15 lazy imports and unpacking in comprehension result expressions

**Missing in other ways:**

- Generator functions support `next`, `send`, `throw`, explicit `close`, `for` loops and delegation to
    iterables, including lazy generator expressions. Some native consumers cannot suspend for host calls;
    see [language.md](language.md#generator-functions).

- User-defined exception classes, and subclasses of other native types.
    Classes inherit only from classes defined in Python and `object`, so the built-in exception types are a fixed set.
- `compile`, `globals` and `__import__` — all raise `NameError`.
    `eval` and `exec` exist (source text only), and so does `locals()`; see [eval_exec.md](eval_exec.md).
- The Python 3.15 builtins `frozendict` and `sentinel` are not defined.
- Third-party packages.
    There is no `sys.path` and no site-packages.
    A supplied [AnyIO subset](anyio.md) provides task groups, lexical cancellation scopes and shielding with explicit platform restrictions.

## Standard library

The following modules are present.
`pydantic` is not part of CPython's standard library: Monty implements a subset of it natively.

| Module          | Divergences                                       |
| --------------- | ------------------------------------------------- |
| `_io`           | [io.md](io.md)                                    |
| `annotationlib` | [annotationlib.md](annotationlib.md)              |
| `asyncio`       | [asyncio.md](asyncio.md)                          |
| `base64`        | [base64.md](base64.md)                            |
| `binascii`      | [base64.md](base64.md)                            |
| `bisect`        | [bisect.md](bisect.md)                            |
| `builtins`      | [builtins.md](builtins.md)                        |
| `collections`   | [collections.md](collections.md)                  |
| `colorsys`      | [modules.md](modules.md#vendored-cpython-modules) |
| `contextlib`    | [contextlib.md](contextlib.md)       |
| `copy`          | [copy.md](copy.md)                                |
| `csv`           | [csv.md](csv.md)                                  |
| `dataclasses`   | [dataclasses.md](dataclasses.md)                  |
| `datetime`      | [datetime.md](datetime.md)                        |
| `decimal`       | [decimal.md](decimal.md)                          |
| `difflib`       | [modules.md](modules.md#vendored-cpython-modules) |
| `errno`         | [errno.md](errno.md)                              |
| `fnmatch`       | [fnmatch.md](fnmatch.md)                          |
| `functools`     | [functools.md](functools.md)                      |
| `hashlib`       | [hashlib.md](hashlib.md)                          |
| `heapq`         | [modules.md](modules.md#vendored-cpython-modules) |
| `html`          | [modules.md](modules.md#vendored-cpython-modules) |
| `html.entities` | [modules.md](modules.md#vendored-cpython-modules) |
| `html.parser`   | [modules.md](modules.md#vendored-cpython-modules) |
| `io`            | [io.md](io.md)                                    |
| `itertools`     | [itertools.md](itertools.md)                      |
| `json`          | [json.md](json.md)                                |
| `keyword`       | [modules.md](modules.md#vendored-cpython-modules) |
| `math`          | [math.md](math.md)                                |
| `operator`      | [modules.md](modules.md#vendored-cpython-modules) |
| `os`            | [os.md](os.md)                                    |
| `os.path`       | [os.md](os.md)                                    |
| `pathlib`       | [pathlib.md](pathlib.md)                          |
| `posixpath`     | [os.md](os.md)                                    |
| `pydantic`      | [pydantic.md](pydantic.md)                        |
| `quopri`        | [modules.md](modules.md#vendored-cpython-modules) |
| `random`        | [random.md](random.md)                            |
| `re`            | [re.md](re.md)                                    |
| `shlex`         | [modules.md](modules.md#vendored-cpython-modules) |
| `stat`          | [modules.md](modules.md#vendored-cpython-modules) |
| `statistics`    | [statistics.md](statistics.md)                    |
| `string`        | [string.md](string.md)                            |
| `sys`           | [sys.md](sys.md)                                  |
| `textwrap`      | [modules.md](modules.md#vendored-cpython-modules) |
| `this`          | [modules.md](modules.md#vendored-cpython-modules) |
| `time`          | [time.md](time.md)                                |
| `token`         | [modules.md](modules.md#vendored-cpython-modules) |
| `tomllib`       | [tomllib.md](tomllib.md)                          |
| `types`         | [types.md](types.md)                              |
| `typing`        | [typing.md](typing.md)                            |
| `unicodedata`   | [unicodedata.md](unicodedata.md)                  |

Many of these modules implement a subset of their CPython API.
`colorsys`, `difflib`, `fnmatch`, `heapq`, `html`, `io`, `keyword`, `operator`, `quopri`, `shlex`, `stat`, `string`, `textwrap`, `this`, `token` and `types` run vendored CPython source.
`itertools` implements every exported name, and `hashlib` implements every guaranteed algorithm.
`tomllib` implements all its public names.
Absent names raise `AttributeError` at runtime and generally fail type checking too.

Notably absent: `enum`, `struct`,
`inspect`, `logging`, `traceback`, `uuid`, `urllib`.
Some of those are absent by design — `socket`, `subprocess`, `multiprocessing`, `threading` and `ctypes` would breach
the sandbox — and others are simply not implemented yet.

The authoritative list is [modules.md](modules.md).

## Things that work but not quite like CPython

A few divergences are worth knowing up front because they change how code behaves rather than whether it runs.
Each links to the page that owns it, which is where the full account lives:

- **`assert` failures get pytest-style messages.** `assert 2 == 5` raises `AssertionError: assert 2 == 5`, not CPython's
    empty `AssertionError`.
    Turn it off with `assert_message_annotations=False` on `checkout()`
    ([assert.md](assert.md)).
- **`re` is backed by Rust's `fancy-regex`**, not CPython's engine: no `bytes` patterns, no `re.VERBOSE` constant, and some
    error messages differ ([re.md](re.md)).
- **Only the class dunders listed above are dispatched.** `__lt__` and `__len__` raise
    `TypeError` as if undefined, while in-place arithmetic dunders are skipped in favor of binary arithmetic
    (`@=` uses the binary `@` protocol).
    `__bool__` and the `__getattr__` family are ignored silently, so an instance is always truthy
    ([classes.md](classes.md)).
- **There is no event loop inside the sandbox.** `async` / `await` work, and `asyncio` exposes
    `run`, `gather`, `sleep`, `wait`, `create_task` with awaitable Task handles, and TaskGroup.
    Queue, TaskGroup, Task cancellation and inspection have bounded
    [supported subsets](asyncio.md#public-queue-subset).
    Host cancellation supports concurrent coroutine cleanup with protected host replies
    ([asyncio.md](asyncio.md#host-cancellation-and-protected-cleanup)).
- **Only UTF-8, ASCII, UTF-16 and UTF-32 codecs exist.** `latin-1` and friends raise `LookupError`
    ([encoding.md](encoding.md)).

## How to go deeper

For a specific feature, open the page in this section named after the builtin, module or construct.
The pages are the `limitations/` directory of the [repository](https://github.com/pydantic/monty), published
verbatim.
If you hit something that is neither in the subset nor on these pages, [open an
issue](https://github.com/pydantic/monty/issues).

The supplied `sandbox` module exposes host-mediated platform capabilities; see
[host functions](../host-functions.md#sandbox-platform-capabilities).
