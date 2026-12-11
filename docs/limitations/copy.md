# `copy`

## Missing from the module

- `copy.replace()` (3.13's `__replace__` protocol).
- `copy.Error` / `copy.error`. Nothing in Monty raises it — the objects that
    cannot be copied raise the `TypeError` CPython's pickler raises for them.

Both are absent from the module namespace rather than stubbed, so they fail
type checking as well as raising `AttributeError` at runtime.

## The reducer protocol is ignored

`__copy__` and `__deepcopy__` are honoured on class instances. Everything else
CPython consults is not: `__reduce__`, `__reduce_ex__`, `__getstate__`,
`__setstate__`, `__getnewargs__` and `copyreg.dispatch_table` are never called.

For an ordinary class the result is the same as CPython's — a new instance of
the same class, built without calling `__init__`, holding a copied `__dict__`.
A class that customises pickling gets a plain attribute copy instead of the
representation it asked for.

Both hooks are looked up on the class. CPython reads `__deepcopy__` off the
*instance* (`getattr(x, "__deepcopy__", None)`), so one set on an instance
rather than its class is honoured there and ignored here; `__copy__` is a
class lookup in CPython too, so that half matches. Setting either to `None`
opts the class out in both, leaving the ordinary attribute copy.

A `__copy__` or `__deepcopy__` that calls a host function (an external
function, or anything reaching the filesystem) raises `NotImplementedError`;
copying runs synchronously and cannot suspend, the same limit `sorted(key=...)`
has.

## Types that cannot be copied

`copy.copy` and `copy.deepcopy` raise `TypeError: cannot pickle '<type>' object`
for modules, open files, coroutines, futures, external functions, iterators of
every kind, dict views, and host class instances.

CPython raises the same error for most of these, but not all: it copies
iterators whose type is picklable, so `copy.deepcopy(iter([1, 2]))` returns a
fresh iterator in CPython and raises here.
`map` and `filter` iterators are also rejected here rather than copied.

The type named in the message is Monty's, so it can differ from CPython's name
for the same object (see [classes.md](classes.md)).

## Immutable values are shared rather than rebuilt

Both `copy.copy` and `copy.deepcopy` return the same object for `datetime`,
`date`, `time`, `timedelta`, `timezone`, `Path`, exception instances, generic
aliases (`list[int]`) and unions (`int | None`), where CPython builds an equal
new one through the pickle protocol.
`timezone.utc` is a singleton in both, so only other offsets show the difference.
`deepcopy` of a `slice` also returns the same object, where CPython rebuilds it.
Monty also shares aliases such as `Literal[[1]]` and `Annotated[int, [1]]`, which CPython rebuilds for both copy operations.
CPython's `deepcopy` copies their lists, so changing a list in the copy changes the original only in Monty.
Likewise, Monty shares a `StopIteration`'s mutable `.value`, which CPython copies in `deepcopy`.
`copy.copy` of a named tuple *does* build a new object, matching CPython.

The cases where sharing is CPython's behaviour too — `str`, `bytes`, `int`,
`tuple` of immutables, `frozenset` and `slice` under `copy.copy`, `range`,
compiled patterns, classes, functions — behave identically.

## Deep nesting is copied further than CPython manages

At a recursion limit of 1000, `deepcopy()` can copy a list nested 999 levels deep in Monty, versus 498 in CPython.
If each level nests a tuple inside a list, the respective limits are 499 and 249.
For deeply nested dicts or class instances, [the worker can crash before raising `RecursionError`](../resource-limits.md#recursion).

## Copying a `random.Random`

A generator copies to a second generator at the same point in the same
sequence, as CPython's does. One that has never been seeded is the exception:
Monty seeds on the first draw rather than at construction, so
copying an unseeded generator gives two that go on to draw *different*
sequences, where CPython's copies agree. Seed it, and the copies agree here
too. See [random.md](random.md).

## The memo

`copy.deepcopy(x, memo)` accepts and populates a caller-supplied memo dict,
keyed by `id()` as CPython's is, and passes it to `__deepcopy__`. It does not
receive CPython's private `_keep_alive` entry (the list CPython stores under
`id(memo)` to pin the sources it has visited), so the memo holds one fewer
entry than CPython's would, and reusing one memo dict across separate
`deepcopy` calls is unsupported — within a single call, sources are pinned.

Passing a `memo` that is neither a dict nor `None` raises
`TypeError: deepcopy() memo must be a dict or None, not <type>`, where CPython
fails later and less clearly (`AttributeError: 'int' object has no attribute 'get'`).
A `frozendict` memo raises the same error, even for an atomic `x`; CPython returns an atomic `x` and raises
`TypeError: 'frozendict' object does not support item assignment` only when it stores a copy in the memo.

Passing the object being copied as its own memo — `copy.deepcopy(d, d)` — raises
`RuntimeError: dictionary changed size during iteration`, because recording the
copy grows the dict being walked. CPython also fails, with
`AttributeError: 'dict' object has no attribute 'append'` from its `_keep_alive`.

## `copy.copy` of a dict re-hashes its keys

`copy.copy(d)` calls keys' `__hash__` methods again in Monty, but not in CPython.
An exception from `__hash__` fails the copy. `d.copy()` does not call these methods.
