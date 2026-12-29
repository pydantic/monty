---
description: "How iter() and iterators work in Monty: when iteration can pause for a host call, limits on two-argument iter() and other differences from CPython."
---

# `iter()` and iterators

## Suspension

`iter(obj)` can suspend in `obj.__iter__()`.
`for` loops, comprehensions, and `functools.reduce()` can suspend while acquiring or advancing an iterator.
`next()` and direct calls to `__next__()` can suspend while advancing an iterator.

`list()`, `tuple()`, `set()`, `frozenset()`, `dict()`, `bytes()`, `collections.deque()`, `collections.Counter()`,
and `collections.defaultdict()` can suspend while consuming an iterable.
On the suspendable path, `tuple()` builds a temporary list, `frozenset()` builds a temporary set, and `bytes()` fills
a temporary byte buffer.

A `map()` or `filter()` callback can suspend when the consumer supports suspension while advancing the adaptor.
Synchronous consumers such as `sum()`, `sorted()`, and `itertools.islice()` drive inputs without yielding to the host.
A host call made in a Python iterator method, generator body, or callback they drive raises `NotImplementedError`
inside that Python code.

When a class defines only `__getitem__`, iteration calls it synchronously.
An external or OS call inside it raises `NotImplementedError`, even in a `for` loop.

## Two-argument `iter()`

- `iter(callable, sentinel)` calls `callable` synchronously. An external or OS call raises `NotImplementedError`.

## Other differences

- `-t` accepts `for x in obj` (though not `a, b = obj`) for a class that opts out of iteration with `__iter__ = None`,
    which raises `TypeError` at runtime as it does in CPython.

- For native containers and iterators, bound `__iter__` and `__next__` methods report `'builtin_function_or_method'`
    (CPython: `'method-wrapper'` for types such as `tuple` and `list_iterator`).
    Unbound methods report `'method_descriptor'` (CPython: `'wrapper_descriptor'`).

- Iterator-specific attributes such as `__length_hint__` are not exposed.
