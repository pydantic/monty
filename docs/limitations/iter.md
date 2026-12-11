# `iter()` and iterators

## Suspension

`iter(obj)` can suspend in `obj.__iter__()`.
`for` loops, comprehensions, and `functools.reduce()` can suspend while acquiring or advancing an iterator.
`next()` can suspend while advancing an iterator.

`list()`, `tuple()`, `set()`, `frozenset()`, `dict()`, `bytes()`, `collections.deque()`, `collections.Counter()`,
and `collections.defaultdict()` can suspend while consuming an iterable.
On the suspendable path, `tuple()` builds a temporary list, `frozenset()` builds a temporary set, and `bytes()` fills
a temporary byte buffer.

Callbacks in `map()`, `filter()`, and `iter(callable, sentinel)` can suspend when the consumer supports suspension while advancing the iterator.
`all()`, `any()`, `sum()`, `min()`, `max()`, `sorted()`, and the [`itertools` adaptors](itertools.md)
also support suspendable iteration. The `key` callbacks of `min()`, `max()`, and `sorted()` can suspend.

Other native consumers, such as `str.join()`, still advance iterators synchronously. A host call made in a Python
iterator method, generator body, or callback they drive raises `NotImplementedError`.

## Other differences

- The vendored type stub is upstream typeshed's verbatim, so `-t` accepts `iter(obj)` for an object with only
    `__getitem__`; Monty has no `__getitem__` iteration fallback and raises `TypeError` at runtime.

- `-t` accepts `for x in obj` (though not `a, b = obj`) for a class that opts out of iteration with `__iter__ = None`,
    which raises `TypeError` at runtime as it does in CPython.

- Built-in iterators lack `__iter__` as an attribute, so `hasattr(iter([1]), '__iter__')` is `False`.
    Container iterators, `map`, `filter`, and `itertools` iterators also lack `__next__` as an attribute; generators
    expose it.
    `iter()` and `next()` still work.

- Iterator-specific attributes such as `__length_hint__` are not exposed.
