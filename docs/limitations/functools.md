---
description: "Monty implements reduce, partial, lru_cache and cache from Python's functools: see which functions are missing and how caching differs from CPython."
---

# `functools` module

Monty implements a small subset of `functools`.
The implemented callables match CPython 3.14 for arguments, values, `repr()` and error messages, apart from the notes
below.

## Implemented

`reduce(function, iterable, /[, initial])`, `partial(func, /, *args, **keywords)`,
`lru_cache(maxsize=128, typed=False)`, and `cache(user_function)`.

## Not implemented

Everything else: `cached_property`, `wraps`, `update_wrapper`, `partialmethod`, `total_ordering`,
`singledispatch`, `singledispatchmethod`, `cmp_to_key`, `get_cache_token`, `WRAPPER_ASSIGNMENTS`, `WRAPPER_UPDATES`.

`functools.Placeholder`, added in 3.14 to skip a positional slot when binding (`partial(f, Placeholder, 2)`), is also
absent, so every bound positional fills a leading slot.

These names are absent from the module namespace rather than stubbed, so they are rejected at type-check time
(`Module 'functools' has no member 'wraps'`) and raise `AttributeError` at runtime.

## Behavioural divergences

- `reduce()` can suspend while advancing `map()` and `filter()`.
    An adaptor such as `itertools.starmap()` still runs its callback synchronously when used with `reduce()`.
    See [iterator suspension](iter.md#suspension).

- **Chains of bound `partial` methods hit [a separate recursion limit](../resource-limits.md#recursion).**
    Repeatedly wrapping the previous method in a `partial`, storing it on a class, and reading it from an instance
    builds such a chain.
    Monty raises `RecursionError: maximum recursion depth exceeded` after roughly a dozen levels; CPython can run thousands.
    Ordinary nesting such as `partial(partial(f, 1), 2)` does not build such a chain.

- **`partial` objects have no `__dict__`.** CPython allows arbitrary attributes on one (`p.x = 1`), which Monty rejects
    with `AttributeError: 'functools.partial' object has no attribute 'x' and no __dict__ for setting new attributes`.
    Assigning to `func`, `args` or `keywords` fails in both, but CPython words it `AttributeError: readonly attribute`.

- **`args` and `keywords` are rebuilt on each access.** `p.args is p.args` is `False`, where CPython returns the same
    objects every time.
    Mutating the dict from `p.keywords` therefore has no effect on what the partial passes on; CPython returns the live
    dict, so mutating it changes later calls.

- **`partial` objects carry no dunder attributes.** `p.__call__` and `p.__doc__` both raise `AttributeError`, where
    CPython has a method-wrapper and the type's docstring respectively.

- **A `partial` crosses the host boundary as its `repr`,** not as a callable.

## Caching divergences

- Cached functions have no `__dict__` and do not copy the wrapped function's metadata
    (`__name__`, `__qualname__`, `__module__`, `__doc__`, or annotations).
    `__wrapped__` is readable but not writable.
- Explicit `__call__` and `__get__` attribute access is unsupported.
- `lru_cache(maxsize=...)` returns a configured wrapper rather than CPython's decorating closure, so its type and
    `repr()` differ.
    For an integer or `None` maxsize, Monty truth-tests `typed` when creating the decorator; CPython waits until the decorator is applied.
    The module does not expose CPython's private `_lru_cache_wrapper` constructor or `_CacheInfo` class.
- Integer `maxsize` values outside the signed 64-bit range are rejected with `TypeError`.
    CPython accepts arbitrarily negative sizes as zero and raises `OverflowError` when decorating with an oversized
    positive size.
    `cache_parameters()` reports normalized integer/boolean settings rather than the original argument objects.
- Eviction does not call `__hash__` or `__eq__` in Monty. CPython can compare colliding keys during eviction.
    The number of hash and equality calls during lookup and insertion can also differ.
- A cached function crossing the host boundary is represented by its `repr`, not a host-callable function.
