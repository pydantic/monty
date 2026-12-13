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
Unpacking, `all()`, `any()`, `sum()`, `min()`, `max()`, `sorted()` and `str.join()` can also suspend while consuming input.
The `key` callbacks for `min()` and `max()` can suspend, but a host call from a `sorted()` or `list.sort()` key raises
`NotImplementedError`.

Synchronous consumers such as `list.extend()` and `math.fsum()` drive inputs without yielding to the host.
A host call made in a Python iterator method, generator body, or callback they drive raises `NotImplementedError`
inside that Python code.
Materialize the input with `list()` first.

## Two-argument `iter()`

- `iter(callable, sentinel)` calls `callable` synchronously. An external or OS call raises `NotImplementedError`.

## Other differences

- The vendored type stub is upstream typeshed's verbatim, so `-t` accepts `iter(obj)` for an object with only
    `__getitem__`; Monty has no `__getitem__` iteration fallback and raises `TypeError` at runtime.

- `-t` accepts `for x in obj` (though not `a, b = obj`) for a class that opts out of iteration with `__iter__ = None`,
    which raises `TypeError` at runtime as it does in CPython.

- For native containers and iterators, bound `__iter__` and `__next__` methods report `'builtin_function_or_method'`
    (CPython: `'method-wrapper'` for types such as `tuple` and `list_iterator`).
    Unbound methods report `'method_descriptor'` (CPython: `'wrapper_descriptor'`).

- Iterator-specific attributes such as `__length_hint__` are not exposed.
