# Exceptions

Monty implements a fixed set of exception classes, listed below. Sandboxed
code **cannot define new exception classes**: classes can inherit only from
classes defined in Python and `object` (see [classes.md](classes.md#inheritance)), so there
is no way to subclass `BaseException`/`Exception`. `raise` must therefore use one of
these built-ins; `raise MyClass()` on a plain user class raises
`TypeError: exceptions must derive from BaseException`, as in CPython.

## Implemented exception classes

`BaseException`, `Exception`, `SystemExit`, `KeyboardInterrupt`,
`ArithmeticError`, `OverflowError`, `ZeroDivisionError`, `LookupError`,
`IndexError`, `KeyError`, `RuntimeError`, `NotImplementedError`,
`RecursionError`, `AttributeError`, `NameError`,
`UnboundLocalError`, `ValueError`, `UnicodeDecodeError`, `UnicodeEncodeError`,
`ImportError`, `ModuleNotFoundError`, `OSError`, `FileNotFoundError`, `FileExistsError`,
`IsADirectoryError`, `NotADirectoryError`, `PermissionError`,
`AssertionError`, `MemoryError`, `StopIteration`, `SyntaxError`,
`TimeoutError`, `TypeError`.

Module-specific: `json.JSONDecodeError` and `tomllib.TOMLDecodeError` (subclasses of `ValueError`),
`re.PatternError` / `re.error`, `io.UnsupportedOperation` (catchable as
both `OSError` and `ValueError`, matching CPython's dual parentage),
`dataclasses.FrozenInstanceError` (a subclass of `AttributeError`) and
`asyncio.InvalidStateError` (a subclass of `Exception`). Hosts see the last one
under CPython's defining-module name, `asyncio.exceptions.InvalidStateError`.

## Exception classes NOT implemented

`Warning` and all its subclasses (`DeprecationWarning`, etc.),
`BufferError`, `EOFError`, `FloatingPointError`, `GeneratorExit`,
`ConnectionError` and subclasses (`ConnectionAbortedError`,
`ConnectionRefusedError`, `ConnectionResetError`,
`BrokenPipeError`), `BlockingIOError`, `ChildProcessError`,
`InterruptedError`, `ProcessLookupError`, `ReferenceError`,
`StopAsyncIteration`, `SystemError`, `TabError`, `IndentationError`,
`UnicodeError` (parent), `UnicodeTranslateError`,
`EncodingWarning`,
`ExceptionGroup` / `BaseExceptionGroup` (see [language.md](language.md)).

## Constructor signature

All exception constructors accept **zero or one string argument** only, except `StopIteration`, which accepts one
argument of any type and keeps it as `.value`.
Multi-argument forms used in CPython (e.g. `OSError(errno, strerror, filename)`,
`UnicodeDecodeError(encoding, obj, start, end, reason)`) are
not supported; passing more than one argument raises an internal error.

## Attributes

- `exc.args` — a tuple with 0 or 1 elements. Always a `tuple`, even when
    empty.

- `str(exc)` — returns the single message string, or `""` if none.

- `KeyError` always carries the missing key's `str()` text rather than the key
    itself, so `str(exc)` and `repr(exc)` quote non-string keys:
    `{}[1]` gives `KeyError('1')` where CPython gives `KeyError(1)`, and a
    `bytes` key gives `KeyError("b'a'")`.
    The key's `__str__` therefore runs when the `KeyError` is raised, which CPython never does.
    An exception from it is replaced by the type name (`KeyError('<K>')`), but a resource limit hit inside it
    ends the run with `MemoryError` or `TimeoutError` where CPython raises a plain `KeyError`.

- `repr(exc)` — `ClassName('message')` matching CPython, **except**
    `UnicodeDecodeError`/`UnicodeEncodeError`: CPython reprs these from their
    real 5-field constructor (`UnicodeDecodeError('ascii', b'\xff', 0, 1, 'ordinal not in range(128)')`), which Monty
    doesn't track, so Monty's
    `repr()` uses the generic single-message form instead.

- The dotted exception classes — `json.JSONDecodeError`, `tomllib.TOMLDecodeError`, `re.PatternError`,
    `binascii.Error`, `binascii.Incomplete`, `_csv.Error`, `statistics.StatisticsError`,
    `asyncio.exceptions.InvalidStateError` — repr under their qualified name:
    `binascii.Error('bad')` where CPython gives `Error('bad')`.
    `type(exc).__name__` and `str(type(exc))` match CPython.
    The `pydantic` exceptions are covered in [pydantic.md](pydantic.md).

- `exc.__cause__`, `exc.__context__` and `exc.__suppress_context__` are read-only: `exc.__cause__ = other` raises
    `AttributeError`, where CPython accepts an exception or `None`.

- An exception rebuilt from a copy loses its chain: one that escapes a nested synchronous call (a `sorted()` key,
    `json.dumps(default=...)`, a `__repr__`, a generator driven by `sorted()`) reaches the outer handler with `__cause__` reset to `None`,
    `__suppress_context__` to `False`, and `__context__` set to the exception the *caller* was handling, if any,
    rather than the one the callee was handling.

- A chain that forms a cycle (`raise e from e`) is only reclaimed when the session ends, since exceptions are not
    cycle-collected.

**Not implemented:** `__traceback__`, `__notes__`, `add_note()`. A traceback printed for an exception with a
`__cause__` or `__context__` shows that exception alone: CPython's chained output (`The above exception was the direct cause of the following exception:`) is not produced, inside the sandbox or at the host boundary.

## Custom subclasses

User `class` definitions are supported, but a class cannot derive from an
exception type (`class Foo(Exception):` raises `TypeError: Monty does not support subclassing 'Exception': ...`),
so there is no way to create a new exception class inside the sandbox. Raising a plain user class instance (`raise MyClass()`) fails
with `TypeError: exceptions must derive from BaseException`.

A host exception whose class subclasses an implemented exception crosses as that
base: a host `class LedgerError(ValueError)`, say, arrives as `ValueError`. The
message survives, but the class name does not — `type(exc).__name__`,
`repr(exc)` and the traceback header all say `ValueError` — so defining a custom
exception type on the host does not preserve its name in the sandbox. A host
`Exception` subclass outside the implemented hierarchy arrives as `Exception`,
and a `BaseException` subclass outside it as `BaseException`; an implemented
class itself crosses unchanged. This applies wherever host code can raise into
the sandbox, including host functions, `os` callbacks and lazy attribute reads,
and the same base class goes back to the host if the exception escapes.

## Control flow in `finally`

`break`/`continue`/`return` inside a `finally` block follows CPython
semantics (the finally body runs exactly once and a `return`/`break`/
`continue` that exits it discards any in-flight exception), but Monty does
not emit CPython 3.14's PEP 765 `SyntaxWarning` for such statements, having
no warnings machinery.

## Attribute errors on type objects

`list.nonexistent` raises `AttributeError: type object 'list' has no attribute 'nonexistent'`, naming the class rather
than the metaclass, and calling it
(`list.nonexistent()`) reports the same message. Both use Monty's name for the
class, which differs from CPython's for one builtin: `pathlib.Path` reports
`PosixPath`, because Monty has a single type where CPython has the `Path`
class and its `PosixPath` instances (see [pathlib.md](pathlib.md)).

## Traceback behaviour

Tracebacks are formatted to match CPython, including the
`File "...", line N, in <function>` lines and `~` caret markers (Monty
uses `~` where CPython uses `^`; the test harness normalizes between
them). Frame names use `<module>` for top-level code.

Known caret divergences:

- CPython suppresses carets on a frame whose location is exactly the call in a
    simple `name = f(...)` assignment or `return f(...)` statement (a noise
    heuristic in `traceback._should_show_carets`); Monty always draws carets for
    the frame's range.
- For a frame whose location spans multiple lines (e.g. a caller frame covering
    a whole multi-line `class` statement), Monty renders the CPython-style source
    block (all lines when the range covers at most three, otherwise
    `...<N lines>...` elision) but never draws caret markers under it, where
    CPython draws multi-line carets for partial-line ranges such as a multi-line
    binary expression.

Monty never emits CPython's `Did you mean: '...'?` suggestions on
`NameError`/`AttributeError`, nor the `Did you mean 'name'?` that CPython adds to an unexpected keyword argument
error. The `NameError`/`AttributeError` divergence is invisible to the test
suite: `scripts/run_traceback.py` strips those suggestions from CPython's output
before comparison, so traceback tests cannot catch it.
