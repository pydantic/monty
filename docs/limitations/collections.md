# `collections` module

`deque`, `namedtuple`, `defaultdict`, `Counter`, `UserDict`, `UserList`, and
`UserString` are implemented against CPython 3.15 apart from the divergences
below. The exact supported surface is pinned by the narrowed typeshed stub and
`crates/monty/tests/collections.rs`. `defaultdict` and `Counter` are exposed as
the type objects themselves (like `deque`), so `type(d) is defaultdict` and
`isinstance(c, Counter)` hold.

## Not implemented

`OrderedDict`, `ChainMap`, and the `collections.abc` submodule. Importing one raises
`ImportError: cannot import name 'OrderedDict' from 'collections' (<stdlib>/collections/__init__.py)` (or `AttributeError`
as an attribute); `import collections.abc` raises `ModuleNotFoundError`. The
narrowed typeshed stub makes `from collections import OrderedDict` a type error
too, rather than something that type-checks and then fails at runtime.

## `deque`

- **`d * 1.5`** raises `TypeError: unsupported operand type(s) for *: 'collections.deque' and 'float'`, where CPython
    says `can't multiply sequence by non-int of type 'float'`. Shared with `list`, and the same for a `complex`
    count.
- **Repeat counts in `[2**63, 2**64)` are accepted** where CPython rejects them:
    Monty's repeat count is a `usize`, CPython's a C `ssize_t`. Only observable
    for a bounded deque, whose result truncates to `maxlen`: `deque([1, 2], maxlen=2) * 2**63` yields
    `deque([1, 2], maxlen=2)` in Monty but `OverflowError`
    in CPython. `2**64` or more raises `OverflowError` in both.
- **Returned to the host as a plain `list`**, so the `maxlen` bound and the
    deque-ness are lost; sending it back yields a `list`. (Same as
    defaultdict/Counter, which arrive as plain dicts.)
- **Mutation during iteration is not detected through `enumerate`/`zip`/`reversed`**:
    those are eager (see [builtins.md](builtins.md)), so
    the deque is fully read before the loop body runs. `for x in d` and explicit
    `iter()`/`next()` detect it exactly as CPython does.
- **Extending from an eager builtin loses the partial result when it raises.**
    `extend`/`extendleft`/`+=` append each item as the source yields it, so an
    iterator raising part-way leaves the earlier items in place, as in CPython.
    But `zip` and `enumerate` are eager (see [builtins.md](builtins.md)), so `d += enumerate(xs)` with a raising
    source raises before the extend begins and appends nothing, where CPython appends whatever was yielded first.

Subclassing (`class Q(deque)`) raises `TypeError`: Monty only supports inheriting from Python-defined classes
and `object` (see [classes.md](classes.md#inheritance)).

## `namedtuple`

Field-name validation matches CPython's messages exactly; see
[namedtuple.md](namedtuple.md) for the tuple-inherited surface and its
divergences. `repr(Point)` is `<class 'Point'>` where CPython gives
`<class '__main__.Point'>`, the repo-wide unqualified-class-name pattern.

## `defaultdict`

- **A `default_factory` cannot call an external or `os` function**; a
    missing-key access then raises `NotImplementedError`. Plain factories (`int`,
    `list`, `lambda`, ordinary functions) work.
    Other synchronous callbacks, such as the `key=` of `sorted`/`min`/`max` and `__repr__`, have the same restriction.
- **Crosses the host boundary as a plain `dict`**: the `default_factory` is a
    function and cannot cross, so sending the dict back yields a plain `dict`.

## `Counter`

- **Unbound Python-defined methods use native receiver representations.**
    `Counter.most_common(mapping)`, `Counter.total(mapping)`, `Counter.elements(mapping)`,
    `Counter.update(mapping, ...)` and `Counter.subtract(mapping, ...)` accept native dictionaries,
    including defaultdicts, but do not invoke a custom receiver's `items`, `values`, or `get` methods.
    Their argument parsing also follows Monty's native method conventions: `self` must be positional,
    and keyword acceptance and argument-count messages can differ from CPython's Python-defined methods.
    `Counter.copy(value)` supports native constructors; custom receiver classes are not supported.

- **`elements()` returns a list**, not CPython's lazy iterator. The values and
    order match, but the whole sequence is built up front, so a very large count
    can hit the memory limit where CPython would stream.

- **Crosses the host boundary as a plain `dict`.**

## Qualified vs bare type names

`deque` and `defaultdict` are C types, so CPython qualifies them
(`collections.deque`) in `repr(T)` and in every type-naming error message
(`unsupported operand type(s)`, `object is not callable`, `object has no attribute`) while `__name__` stays bare
(`'deque'`); Monty matches both
surfaces.

`Counter` is a Python-level class, so CPython gives the bare name everywhere
except `repr(Counter)`, which is `<class 'collections.Counter'>` where Monty
writes `<class 'Counter'>`. Everywhere else — `__name__`, the `cannot use ...`
unhashable clause, other type-naming errors — the bare name matches.

Counting an unhashable element (`Counter([[1]])`, `Counter().update([[1]])`) raises
`TypeError: cannot use 'list' as a dict key (unhashable type: 'list')`, where CPython's `_count_elements` says only
`unhashable type: 'list'`.
`Counter.subtract()` matches CPython, which counts through `dict.get()` there.

## `UserDict`, `UserList`, and `UserString`

Vendored from CPython 3.15.3 with the following temporary divergences:

- **Do not inherit from `collections.abc` ABCs**: Monty does not yet vendor
    `abc` or `_collections_abc`, so the mixin methods from `MutableMapping`,
    `MutableSequence`, and `Sequence` are inlined on the classes instead.
- **`__copy__` is omitted on `UserDict` and `UserList`**: CPython's `__copy__`
    reads and writes `instance.__dict__`, which Monty does not expose yet.
    `UserDict.copy()` and `UserList.copy()` still return a fresh copy of `self.data`.
- **`UserDict.__or__` / `__ror__` do not accept `frozendict`**: Monty has no
    `frozendict` builtin.
- **`reversed()` does not accept `UserList` or `UserString`**: Monty's
    `reversed()` builtin does not dispatch `__reversed__` on user instances
    (see [classes.md](classes.md)); call `__reversed__()` directly instead.
