# Exceptions

Monty implements a fixed set of built-in exception classes, listed below. Sandboxed
code can define custom exception classes by subclassing `BaseException` or any of its
derived types (see [classes.md](classes.md#inheritance)). Multiple inheritance between exception
bases is subject to CPython's instance layout conflict rules. `raise` must use an exception
class or instance; `raise MyClass()` on a plain user class that does not derive from `BaseException`
raises `TypeError: exceptions must derive from BaseException`, as in CPython.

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

## Constructor and attribute divergences

Sandbox-side instances of `OSError` (`errno`, `strerror`, `filename`), `SyntaxError` (`msg`, `filename`, `lineno`, `offset`, `text`), `UnicodeDecodeError`/`UnicodeEncodeError` (`encoding`, `object`, `start`, `end`, `reason`), and `JSONDecodeError`/`TOMLDecodeError` (`msg`, `doc`, `pos`, `lineno`, `colno`) do not validate CPython's specific constructor signatures or expose those per-type attributes inside the sandbox.
VM-raised `AttributeError` leaves `.name` and `.obj` as `None`, and VM-raised `ImportError` / `ModuleNotFoundError` leave `.path` as `None` (though `.name` is populated).

`KeyError` carries the missing key's `str()` text rather than the key itself, so `str(exc)` and `repr(exc)` quote non-string keys: `{}[1]` gives `KeyError('1')` where CPython gives `KeyError(1)`, and a `bytes` key gives `KeyError("b'a'")`.
The key's `__str__` runs when the `KeyError` is raised, which CPython never does.
An exception from it is replaced by the type name (`KeyError('<K>')`), but a resource limit hit inside it ends the run with `MemoryError` or `TimeoutError` where CPython raises a plain `KeyError`.

`repr(exc)` uses the generic args form; VM-raised `UnicodeDecodeError` and `UnicodeEncodeError` therefore differ from CPython's five-field repr, while missing-key `KeyError` and dotted exception classes have the divergences described above.

The dotted exception classes — `json.JSONDecodeError`, `tomllib.TOMLDecodeError`, `re.PatternError`, `binascii.Error`, `binascii.Incomplete`, `_csv.Error`, `statistics.StatisticsError`, `asyncio.exceptions.InvalidStateError` — repr under their qualified name: `binascii.Error('bad')` where CPython gives `Error('bad')`.

**Not implemented:** `__traceback__`, `__notes__`, `add_note()`.
A traceback printed for an exception with a `__cause__` or `__context__` shows that exception alone: CPython's chained output (`The above exception was the direct cause of the following exception:`) is not produced, inside the sandbox or at the host boundary.

## Custom subclasses

User `class` definitions can subclass `BaseException` or any built-in exception type; see [classes.md](classes.md#inheritance)
for shared inheritance and MRO rules.

Divergences from CPython for custom exception subclasses:

- **Host representation**: When an unhandled custom exception reaches the host boundary, its `exc_type` is reported as
    the nearest built-in exception base (e.g., `ExcType::ValueError` for `class MyValError(ValueError)`), while its class
    name is preserved in formatted traceback displays (`MyValError: message`) across both in-process execution and the
    wire protocol (`monty-proto` / `pydantic_monty` / `@pydantic/monty` / `monty-pool`).
- **Unsupported dunder protocols**: Custom exception instances support `__init__`, `__new__`, `__str__`, `__repr__`,
    `__eq__`/`__ne__` (and comparison dunders), `__hash__`, `__copy__`/`__deepcopy__`, and descriptor
    `__get__`/`__set__`/`__delete__`. Other class dunders (`__bool__`, `__len__`, `__call__`, `__getitem__`,
    `__contains__`, `__iter__`, `__int__`, arithmetic, `__enter__`/`__exit__`) are not dispatched on exception
    instances.
- **Unhandled `KeyError` quoting**: Unhandled `KeyError` (and custom subclasses) tracebacks omit string quotes around
    the message (`KeyError: missing` instead of `KeyError: 'missing'`).
- **`asyncio.create_task` exception flattening**: When a spawned `asyncio` task fails with an unhandled custom
    exception, awaiting the task re-raises the nearest built-in exception type without the custom class or custom
    attributes.
- **Bare `raise CustomError` is synchronous**: Instantiating a bare exception class inside `raise CustomError` cannot
    suspend on external/OS calls (unlike `raise CustomError()`), raising `NotImplementedError` instead.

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
