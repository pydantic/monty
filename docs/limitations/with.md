# `with` statement (context managers)

User-defined `__enter__` and `__exit__` may suspend on host calls, unlike `__repr__` and `__str__`
(see [classes.md](classes.md)).

## Multiple context managers

For async context-manager limitations, see [asyncio.md](asyncio.md#async-def-await).

## Supported but desugared

- **Multiple context managers in a single `with`** (`with a() as x, b() as y:`)
    is parsed as semantically equivalent nested `with` blocks: the leftmost
    manager enters first and exits last. This matches CPython's left-to-right
    enter, right-to-left exit ordering exactly. Tracebacks point at the
    inner-most `with` line, not the original multi-item line.

    Each extra item counts against the parser's nesting budget as if it were
    written as explicitly nested `with` blocks; see
    [language.md](language.md).

## Not supported

- **`contextlib.ExitStack` and async helpers** remain unavailable; see [contextlib.md](contextlib.md).

## Behavioural divergences

- The third argument to `__exit__` is always `None`, even on an exception. CPython passes a traceback object.
- Monty looks up `__exit__` when the block exits; CPython binds it on entry.
    Reassigning the class's `__exit__` during the block calls the new function in Monty and the original in CPython.
    Deleting it with no inherited replacement raises `AttributeError` on exit in Monty.
- Direct `obj.__exit__(...)` on a **built-in** context manager requires
    **exactly three** positional arguments; any other arity raises
    `TypeError`. CPython's file/`IOBase.__exit__` is declared `*args` and
    accepts any number, so `f.__exit__()` returns `None` there but raises in
    Monty.
