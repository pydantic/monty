---
description: "How Python's with statement works in Monty: how context managers and nesting differ from CPython, and no support for async with or contextlib."
---

# `with` statement (context managers)

User-defined `__enter__` and `__exit__` may suspend on host calls, unlike `__repr__` and `__str__`
(see [classes.md](classes.md)).

## Multiple context managers

- **Multiple context managers in a single `with`** (`with a() as x, b() as y:`) each count against the
    [source nesting limit](language.md#source-nesting-depth), as if written as nested `with` blocks.
    Tracebacks point at the innermost `with` line, not the original multi-item line.

## Not supported

- **`async with`** is [rejected at parse time](language.md#statements-rejected-at-parse-time).
- **`contextlib`** (`@contextmanager`, `ExitStack`, etc.) — the module is not
    available; only the language-level `with` statement is.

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
