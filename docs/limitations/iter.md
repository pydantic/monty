# `iter()` and iterators

- Native consumers such as `list.extend()` and `math.fsum()` cannot suspend inside a user-defined `__iter__` or
    `__next__`. A host call raises `NotImplementedError` inside the method. Materialize the input with `list()` first.
    See [generator functions](language.md#generator-functions) for consumers that support suspension.

- `iter(callable, sentinel)` runs `callable` synchronously, so one that calls an external/OS function cannot suspend and
    raises `NotImplementedError`. Same limitation as `sorted(key=...)`.

- The vendored type stub is upstream typeshed's verbatim, so `-t` accepts `iter(obj)` for an object with only
    `__getitem__`; Monty has no `__getitem__` iteration fallback and raises `TypeError` at runtime.

- `-t` accepts `for x in obj` (though not `a, b = obj`) for a class that opts out of iteration with `__iter__ = None`,
    which raises `TypeError` at runtime as it does in CPython.

- For native containers and iterators, bound `__iter__` and `__next__` methods report `'builtin_function_or_method'`
    (CPython: `'method-wrapper'` for types such as `tuple` and `list_iterator`).
    Unbound methods report `'method_descriptor'` (CPython: `'wrapper_descriptor'`).

- Iterator-specific attributes such as `__length_hint__` are not exposed.
