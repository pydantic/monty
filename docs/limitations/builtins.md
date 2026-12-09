# Built-in functions

Monty implements a subset of CPython's builtins. Referencing any name not
listed here raises `NameError` at runtime; there is no fallback to a host
Python.

## Implemented builtin functions

`abs`, `all`, `any`, `ascii`, `bin`, `callable`, `chr`, `delattr`, `divmod`, `enumerate`, `eval`, `exec`, `filter`,
`format`, `getattr`, `hasattr`, `hash`, `hex`, `id`, `isinstance`, `issubclass`, `iter`, `len`,
`locals`, `map`, `max`, `min`, `next`, `oct`, `open`, `ord`, `pow`, `print`, `repr`,
`reversed`, `round`, `setattr`, `sorted`, `sum`, `type`, `zip`.
`eval`, `exec` and `locals` are described in [eval_exec.md](eval_exec.md).

## Implemented type constructors (also builtins)

`bool`, `bytes`, `classmethod`, `complex`, `dict`, `float`, `frozenset`, `int`, `list`, `object`, `property`, `range`,
`set`, `slice`, `staticmethod`, `str`, `super`, `tuple`. Exception classes (`ValueError`,
`TypeError`, etc.) are also names in the builtin namespace.
See [classes](classes.md#object) for limitations on `object`.

## Builtins that are NOT implemented

These raise `NameError`:

- **Code objects and imports**: `compile`, `__import__`.
- **Namespace introspection**: `globals`, `vars`, `dir`.
- **Interactive**: `input`, `breakpoint`, `help`.
- **Construction / coercion**: `bytearray`, `frozendict`, `memoryview`, `sentinel`.
- **Other**: `aiter`, `anext`.

## The `builtins` module

`import builtins` gives a module whose attributes are the builtins above, the exception classes Monty exposes as
builtin names (see [exceptions.md](exceptions.md)), and the constants `True`, `False`, `None`, `Ellipsis`, `NotImplemented` and
`__debug__`.
It differs from CPython's:

- **Read-only.** Assigning an attribute raises
    `AttributeError: 'module' object has no attribute 'len' and no __dict__ for setting new attributes`;
    deleting one raises `AttributeError: 'module' object has no attribute 'len'`.
    In CPython `builtins.len = f` succeeds and changes what the bare name `len` means in every module;
    Monty resolves bare builtin names from a fixed table, so no write can change them.
- **Only implemented builtins.** The names listed as not implemented above, the exception classes Monty lacks
    (such as `ExceptionGroup` and `StopAsyncIteration`), `__import__` and `__build_class__` raise `AttributeError`.
    So do module dunders such as `__name__`, `__doc__`, `__spec__` and `__dict__`.
- **Not shared.** Each `import builtins` builds a new module object, as for other native modules
    (see [modules.md](modules.md)).
- **`repr()`** is `<module 'builtins'>`, without CPython's `(built-in)`.

## Behavioural divergences

- **Sequence repetition counts outside the index range** raise `OverflowError: cannot fit 'int' into an index-sized integer`.
    CPython 3.15's specialized `str` and `bytes` repetition sometimes reports `Python int too large to convert to C ssize_t` instead.
- **`__class__` on builtin instances** — some builtin instances, such as lists, raise `AttributeError`
    when reading `__class__`. Use `type(x)`.
- **Call-only builtin methods.** Reading `list.__class_getitem__` or `int.bit_length` raises `AttributeError`,
    even though `list.__class_getitem__(int)` and `(3).bit_length()` work.
    Direct calls to registered special methods include `list.__getitem__(items, 0)` and `str.__format__('x', '>5')`.
    Counter's Python-defined methods have additional receiver restrictions (see [collections.md](collections.md#counter)).
- **Special methods on builtin containers.** `list`, `tuple`, named tuples, `str`, `bytes`, `dict`, `set`,
    `frozenset`, `range`, `collections.deque` and the dict views define their item, membership, equality, ordering,
    concatenation, repetition and `__repr__` special methods (`__len__`, `__getitem__`, `__contains__`, `__eq__`,
    `__lt__`, `__add__`, `__mul__`, ...); `int` defines only `__index__`.
    The mutable containers have no `__hash__`, where CPython sets it to `None`.
    Calling one through the wrong type, as in `tuple.__len__([])`, raises
    `TypeError: descriptor '__len__' for 'tuple' objects doesn't apply to a 'list' object`
    (CPython: `descriptor '__len__' requires a 'tuple' object but received a 'list'`).
    These are still missing:
    - `__iter__` on every type but `list` and `str`, and `__reversed__` on all of them;
    - the set operators (`__and__`, `__or__`, `__sub__`, `__xor__` and their reflected and in-place forms) on
        sets and the dict key and item views, and `dict`'s `__or__`, `__ror__` and `__ior__`;
    - `__rmod__` on `str` and `bytes`, `range.__bool__`, and `__getnewargs__` on `tuple`, `str` and `bytes`;
    - every special method of `int` other than `__index__`, such as `__add__`, `__eq__`, `__lt__` and `__hash__`;
    - the methods CPython inherits from `object`, such as `__sizeof__`, `__eq__` and `__hash__` on `dict_values`,
        and the ordering methods on `dict`, `range` and the dict views.
- **Date method receivers.** Direct calls to supported `date` methods accept `datetime` receivers (see [datetime.md](datetime.md)).
- **`str.translate()`** — a table entry (from a dict or `str.maketrans()`) that maps to a surrogate code point
    (`0xD800`–`0xDFFF`) raises `ValueError: character mapping must be in range(0x110000)`, because Monty strings cannot
    hold lone surrogates.
- **Large integer literal identity** — `a = 18446744073709551616; b = 18446744073709551616; a is b` is `False`
    in Monty for literals outside the signed 64-bit range. CPython may return `True`.
    Repeated loads of one literal share its identity; use `==` to compare numeric values.
- **`hash(x)`** — Monty hashes `str`, `bytes`, `float`, `complex` and every container with
    its own algorithm, so the values differ from CPython's. Only `bool`,
    small `int`, and a `float` or `complex` equal to one of them agree: an `int` hashes to itself, which is what CPython does
    while `abs(x) < 2**61 - 1`, but CPython reduces modulo `2**61 - 1` from
    there up (`hash(2**62)` is `2` in CPython, `4611686018427387904` in Monty)
    and Monty hashes an `int` too large for an `i64` differently again. Monty's
    hashes are stable within a run and across runs of the same build (there is
    no hash randomisation), but never persist one or compare one against a
    CPython hash. `sys.hash_info` is not exposed, so the parameters CPython
    publishes are unavailable (see [sys.md](sys.md)).
- **a set iterated while it is mutated may yield a newly added element** —
    Monty's sets keep insertion order, so an element added during iteration is
    appended after the cursor and gets yielded. CPython places it by hash, which
    can put it behind the cursor and out of that walk's reach. Both engines raise
    `RuntimeError: Set changed size during iteration` when the size changes; this
    is only about which walk sees a same-size replacement.
    Monty also stops a set walk once it has yielded the set's starting length,
    where CPython keeps going: replacing each element as it is visited yields
    every replacement in CPython but only the original elements in Monty.
- **`is` and `id()` on short strings** — equal strings of 2–15 UTF-8 bytes can share an identity.
    For example, `bin(4) is bin(4)` is `True` in Monty and `False` in CPython.
- **Some dict copies re-hash the keys** — `{**d}` and `copy.copy(d)` call `__hash__` again in Monty, but not in CPython.
    A `__hash__` that raises can make the copy fail. `dict(d)`, `defaultdict(factory, d)`, `d.copy()` and `Counter.copy()`
    do not call key methods while copying. Neither does updating an empty `Counter` from a dict before applying
    keyword counts. `set.copy()` and `frozenset(f)` on a frozenset do not re-hash elements.
- **Equality callbacks while copying dicts** — Monty's copies that reuse hashes do not call key `__eq__`.
    CPython may call it when copying a dict after deletions; the call can raise or change which keys survive.
- **Dict/set lookups under a mutating `__eq__`** can repeat comparisons with other keys more often than CPython if
    `__eq__` moves the entry being compared. Adding colliding keys alone does not repeat comparisons in Monty.
    If `__eq__` adds a colliding key on every comparison, the lookup does not finish on its own.
    Monty raises `TimeoutError` if it hits a duration limit.
- **Set algebra under a mutating `__eq__`** — `-`, `&`, `^`, in-place intersection (`&=`), and their method
    forms walk one of the two sets while user `__eq__` code can run. Monty
    raises `RuntimeError: Set changed size during iteration` if that code adds
    or removes an element from the set being walked, where CPython carries on
    over its live table and returns a result. The operand Monty is not walking
    is snapshotted before the operation begins, so mutating that one is never
    observed at all — `s | t` and `t.update(s)` see all of `s`'s original
    elements even when `__eq__` clears `s` partway through, where CPython's
    merge stops early.
    With `s`'s own `__eq__` clearing `s` on a match, `s.isdisjoint(t)` returns `False` in Monty and `True` in CPython.
    In-place `|=`, `-=`, `^=`, and `&=` ignore changes that `__eq__` makes to their right operand.
    The same applies to `difference_update()`, `intersection_update()`, `symmetric_difference_update()`, and `update()`
    for `set` or `frozenset` arguments.
- **Dict-view set operators re-hash the view's own keys** — `d.keys() - s`, `|`, `^` and their reflected forms call
    `__hash__` on each key; CPython usually does not. If `__hash__` or a colliding `__eq__` resizes the dict, Monty
    raises `RuntimeError: dictionary changed size during iteration` even in cases where CPython completes, such as
    `d.keys() - s`. Changes to the operand that is not the view are ignored.
    With a `frozenset` on the left and a keys or items view on the right, `-`, `|`, and `^` return a `frozenset`
    rather than a `set`.
- **`enumerate`, `zip` and `reversed` are eager, not lazy** — each returns a `list`, so
    `type(enumerate(x)).__name__` is `'list'` rather than `'enumerate'`.
    The whole result is held in memory, and `enumerate(itertools.count())` never returns until a resource limit trips.
    Results can be indexed and re-iterated, unlike CPython's iterators.
    Mutating the source from inside the loop body is not observed, so `dict`, `set` and `collections.deque` do not
    report mutation during iteration through these builtins.
    `zip` stops at the shortest input, so pairing an infinite iterable with a finite or empty one stays bounded.
    See [itertools.md](itertools.md).
- **`map` and `filter` callbacks cannot suspend through synchronous consumers**, such as `sorted(map(f, xs))`.
    Use `list()`, a comprehension or explicit `next()` when the callback needs to call the host.
    Their iterator attributes have the restrictions listed in [iter.md](iter.md).
- **Arity-error wording for some str/bytes methods** — a handful of
    keyword-accepting methods (e.g. `str.split`, `str.rsplit` and the `bytes`
    equivalents) report too-many-arguments as `split expected at most 2 arguments, got 3`, where CPython 3.14's Argument
    Clinic pre-counts
    positionals *plus* kwargs and says `split() takes at most 2 arguments (3 given)`. Methods audited against CPython
    (`encode`, `decode`,
    `expandtabs`, `splitlines`, `replace`, …) already match; the remainder
    need a per-function `at_most_total` audit.
- **`int(x, base=10)`** — string/bytes parsing accepts ASCII digits only;
    CPython also accepts non-ASCII Unicode decimal digits (`int('١٢')` == 12),
    which Monty rejects with `invalid literal for int() with base 10`.
- **`float(x)`** — string parsing accepts ASCII digits only; CPython also accepts Unicode decimal digits
    (`float('١.٥')` == 1.5), which Monty rejects with `could not convert string to float`.
- **`slice`** — slice bounds and the `length` argument to `slice.indices(length)` are saturated to `i64::MIN`/`i64::MAX` when outside the `i64` range; sequence lengths are represented as `usize`.
- **User-defined equality in range membership** — Monty does not iterate over the range to compare an arbitrary
    probe with its elements. CPython can fall back to that comparison for objects outside its integer fast path.
- **`isinstance(obj, T)`** — `T` must be a built-in type (`int`, `str`,
    `list`, ...), a built-in exception class, a sandbox-defined class (see
    [classes.md](classes.md)), a `|` union of those (see [typing.md](typing.md)),
    or a tuple of those. Passing a host-supplied dataclass / namedtuple as the
    second argument raises `TypeError`.
- **`iter()`** — see [iter.md](iter.md) for iterator and `iter(callable, sentinel)` divergences.
- **`pow(base, exp)` and `base ** exp` with integer operands** raise `OverflowError: exponent too large` for positive exponents above `2**64 - 1`, except for bases 0, 1 and -1.
    Within that range, an oversized result can still exceed the [memory budget](../resource-limits.md#memory).
- **`pow(base, exp, mod)`** with large operands can run past the [execution-time budget](../resource-limits.md#time) before Monty stops it.
- **`pow(base, exp)` and `**` with float operands and a real result** — overflow raises
    `OverflowError` like CPython, always worded
    `(34, 'Numerical result out of range')` (glibc's `strerror(ERANGE)`; CPython
    on macOS and Windows says `(34, 'Result too large')`), and `exc.args` is that
    text as one string rather than CPython's `(34, '...')` tuple.
- **`sorted(iterable, *, key=None, reverse=False)`** — `key` and `reverse`
    must be passed by keyword; positional forms raise `TypeError`.
- **`round(n, ndigits)` for an int `n`** — `ndigits` values outside the i64 range are clamped by sign.
    For a hugely negative `ndigits`, CPython tries to materialise `10**-ndigits` and dies with `MemoryError`
    where Monty returns `0` immediately.
- **Identity of host-supplied callables** — host functions passed in as inputs
    (`MontyObject::function(...)`) lose their host object identity at the sandbox
    boundary. Live external functions are identified by lookup name, so distinct
    host callables with the same name share `is`, equality, `id()`, and `hash()`
    results. Once the last sandbox reference is dropped, a later conversion of
    that name may create a new function object.
- **Type objects across the host boundary** — a `type` object (a class, not an
    instance) round-trips in both directions.
    - *Sandbox → host* (external/OS-call argument, or a `.run()` return value): the
        type is reconstructed as the corresponding host class. Genuine builtins
        (`int`, `str`, `type`, `bytes`, `list`, `dict`, `property`, …) resolve to the
        real builtin; Monty's modeled stdlib types map to their host stdlib class:
        `datetime`/`date`/`timedelta`/`timezone` → `datetime.*`,
        `re.Pattern`/`re.Match` → `re.*`, the binary/text file types → `io.*`. The
        `pathlib.Path` class maps to `pathlib.PurePosixPath`, consistent with how Path
        *instances* round-trip, and instantiable on every host OS. A type with no
        faithful host class (e.g. an internal function or cell type) cannot be
        reconstructed and surfaces as an `AttributeError` from the host call.
    - *Host → sandbox* (input, or an external-call return value): the same recognized
        builtins and modeled stdlib types are preserved as type objects, so
        `isinstance(x, the_type)` works inside the sandbox. Recognition is by
        type-object **identity**, not class name/module, so a class that forges
        `__name__`/`__module__` to impersonate a builtin is *not* treated as one. Every
        `pathlib` path class collapses to `PurePosixPath` (it re-emerges as
        `PurePosixPath`). A host class Monty does **not** model (e.g. a user-defined
        class) is not preserved as a type; it degrades to a callable, appearing inside
        the sandbox as a `function` rather than a `type`.
