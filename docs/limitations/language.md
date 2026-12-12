# Python language / parser

Monty parses Python source with Ruff's parser but rejects several constructs
at parse time. Constructs in the rejection lists below raise `NotImplementedError`
(prefixed with "The monty syntax parser does not yet support ") at compile time,
before any code runs. Other restrictions are described in their feature sections.

## Statements rejected at parse time

- **`**kwargs` in a class statement**. See [classes.md](classes.md).
- **`try*` / `except*` exception groups** — PEP 654 syntax rejected.
- **`type` aliases** (PEP 695 `type Foo = int`).
- **`async for` loops** and **async comprehensions**.
- **Lazy imports** — `lazy import x` and `lazy from x import y` are rejected rather than run eagerly.

## Expressions rejected at parse time

- **Template strings (t-strings)** — PEP 750.

## Generator functions

Synchronous generator functions and generator expressions support direct `next(g[, default])`, `g.send(value)`,
`g.throw(exception)`, explicit `g.close()`, `for` loops, collection constructors and iterable delegation.
Generator expressions acquire their outermost iterator immediately; their elements, filters and inner iterables run when advanced.
`all`, `any`, `sum`, `min`, `max`, `sorted`, string `join`, `list`, `tuple`, `dict`, `set`, `frozenset`, `bytes`, and unpacking
can suspend while consuming generators and custom iterables.

- `throw` accepts one exception instance or built-in exception class. The legacy
    multiple-argument throw form is unavailable.
- Generator inspection attributes such as `gi_frame` and `gi_yieldfrom` are unavailable.
- Native-only consumers, including `list.extend` and `math.fsum`, advance generators synchronously.
    A host call inside such a generator raises `NotImplementedError` at the call site; the Rust consumer cannot be checkpointed mid-call.
    Materialize with `list` first when these consumers need items produced by host calls.
- `sorted` and `list.sort` still evaluate `key` callbacks synchronously; a host call from the key raises
    `NotImplementedError`. `min` and `max` key callbacks can suspend.
- Async generator bodies are supported for [`contextlib.asynccontextmanager`](contextlib.md),
    but general async iteration and the async generator method API are unavailable.
- Releasing a generator, including one suspended in `try/finally`, does not run
    guest cleanup.

## Starred unpacking

Anything Monty can iterate may follow a `*`, matching CPython: `[*xs]`,
`(*xs,)`, `{*xs}`, `f(*xs)`, `a, b = xs` and `a, *b = xs` all accept whatever
`list(xs)` accepts.

Passing a non-iterable to a call, `f(*1)`, reports
`TypeError: Value after * must be an iterable, not int`, the same wording as a
list literal. CPython instead names the callable by its module-qualified
`__qualname__`: `__main__.f() argument after * must be an iterable, not int`,
and correspondingly `__main__.C.m()`, `__main__.<lambda>()` or
`__main__.outer.<locals>.inner()`. Monty does not build module-qualified names
(see the class-name note in [collections.md](collections.md)), so it reports the generic form.

A duplicate keyword from `**` unpacking names a `def` or `lambda` as CPython does, by module and
`__qualname__` (`__main__.outer.<locals>.inner() got multiple values for keyword argument 'a'`).
A method called through an attribute is named by its receiver's type instead: `obj.method(a=1, **{'a': 2})`
reports `C.method()` and `C.method(obj, a=1, **{'a': 2})` reports `type.method()`, where CPython gives
`__main__.C.method()` for both.

Unpacking a named tuple into too few targets reports its total length, for example
`ValueError: too many values to unpack (expected 1, got 2)`. CPython omits `got 2` for named tuples.

See [comprehensions.md](comprehensions.md) for restrictions on comprehension targets and result expressions.

## Deletion

Invalid targets such as `del *x` raise `SyntaxError: Invalid delete target`, where CPython names the kind of target.

## Source nesting depth

- AST nesting is capped at 200 levels (30 in debug builds); exceeding it raises
    `SyntaxError: Source is too deeply nested`.
- The budget is shared across every nesting-producing construct (parens, calls, subscripts, attribute chains, operators,
    comprehensions, control-flow blocks, `with`, etc.), including the synthetic nesting from a flat multi-item `with`;
    see [with.md](with.md).
- The message differs from CPython, which uses construct-specific wording (`too many nested parentheses`,
    `too many statically nested blocks`, …).
- Class-body annotations count against the budget, as do class-variable values and method parameter defaults; all
    three are walked before being parsed.
- A source longer than `CompileOptions::source_scan_threshold` bytes (4 KiB by default) is first scanned token by
    token and rejected with the same `SyntaxError` when its estimated parser nesting exceeds the cap.
- The scan counts open brackets, indented blocks, prefix operators, `**` right operands, lambda bodies, `else`
    branches, f-string format specs and the `+` and `-` of `case` complex-literal patterns, so one expression holding
    more than 200 of those open at once, with no comma, newline or lower-precedence operator between them, is rejected
    even where CPython would accept it.
    A long literal such as `[-1, -2, ...]` releases the count at every comma.
    A logical line starting with a variable named `case` counts its binary `+` and `-` the same way.
- A string literal longer than 200 bytes with more than 200 unbalanced brackets is rejected by the scan even when
    it is plain data.
- A source longer than 2,000 bytes whose AST nests more than 2,000 levels deep (300 in debug builds) is rejected with
    the same `SyntaxError` as soon as it is parsed.
    A flat chain such as `1 + 1 + ...` or `a.b.b...` nests one level per link without tripping the scan, and so does
    source the parser recovers from a syntax error in, such as a repeated `not a <`.
    That check runs before any syntax error is reported, so such a source raises
    `Source is too deeply nested` where CPython reports the syntax error.
    It also covers parts of the AST the cap above never reaches, such as an annotation the compiler discards.
- With type checking on, the whole AST is checked against the cap before the type checker runs, whatever the source's
    length.
    That includes function parameter and return annotations.
    Every string literal longer than the remaining budget is parsed as a forward-reference annotation and counted
    from the depth it sits at, so a string that parses as a deeply nested expression is rejected even when it is data.
    A string that does not parse is rejected only when the AST recovered from it nests more than 20,000 levels deep
    (3,000 in debug builds), which takes data that lexes as one long operator chain, such as several thousand absolute
    paths on consecutive lines.
    A string over the remaining budget that sits inside eight enclosing string literals is rejected without being
    parsed.
- Only Rust hosts can change the threshold, with `CompileOptions { source_scan_threshold: n, ..CompileOptions::default() }`
    (`0` scans every source, `usize::MAX` never scans); Python and JavaScript sessions use the default.

## Compilation size limits

- Source larger than 4,294,967,295 UTF-8 bytes raises `SyntaxError`.
- Monty limits each scope to 65,535 distinct names, each call to 255 explicit positional and 255 explicit keyword arguments, and each unpacking level to 255 targets.
    See [comprehensions](comprehensions.md) and [pattern matching](match.md#parse-time-checks) for their separate limits.
- A `finally` block that needs more than 1,024 copies of its body at compile time raises `SyntaxError`.
    CPython has no equivalent limit.

## Imports

- Imports can load bundled modules, [host modules](modules.md#host-modules) and
    [modules from files](modules.md#modules-from-files).
    Monty does not search the host Python installation.
- Relative imports (`from . import x`, `from ..pkg import y`) resolve against the importing module's `__package__`,
    else its `__name__` (less the last component unless `__path__` is set), as CPython does, with these differences:
    - `__spec__` is never consulted, and falling back on `__name__` issues no `ImportWarning`.
    - The main script and REPL feeds have no package, even if they assign `__package__`, so a relative import there
        raises `ImportError: attempted relative import with no known parent package`.
        `exec()` with an explicit globals dict reads that dict's `__package__` and `__name__`.
    - Each component of the resolved package name must be a Python identifier and not a keyword.
        For example, with `__package__ = 'my-plugin'`, `from . import x` raises `ModuleNotFoundError` even if the
        package exists; CPython can import it.
    - If neither `pkg` nor `pkg.sub` is loaded, `exec('from . import x', {'__package__': 'pkg.sub'})` raises
        `ModuleNotFoundError` naming `pkg.sub` instead of importing `pkg` first as CPython does.
        This can fail even when both packages exist, including when a previous import of those packages raised.
    - If `pkg/__init__.py` imports `pkg.sibling` and then raises, a later `from .sibling import x` in a surviving
        module of `pkg` can rerun the initializer, repeating its side effects or raising again.
        CPython uses the cached `pkg.sibling` without rerunning the initializer.
    - With `__package__ = 'os.path'`, `from .missing import x` reports `No module named 'posixpath.missing'` instead
        of naming `os.path.missing` as CPython does.
- `__import__` is not defined.

## `__future__` imports

`from __future__ import ...` is a compiler directive, not a real import: it
binds nothing. Of CPython's ten features, eight became mandatory in Python 3.7
or earlier and so are inert there too. `annotations` is recorded on the
module's code, and on the `exec()` snippets and later REPL feeds that inherit
it: a class body under it stores its annotations as PEP 563 strings in
`__annotations__` and a `def`'s `__annotate__` returns the strings, which
`typing.get_type_hints()` evaluates as forward references (see
[typing.md](typing.md#annotations)). Divergences:

- **`barry_as_FLUFL`** (PEP 401) raises
    `NotImplementedError: "The monty syntax parser does not yet support the 'barry_as_FLUFL' future feature"`.
    CPython accepts it, making `<>` the inequality operator and `!=` a
    `SyntaxError`; Monty parses neither differently, so the import is rejected
    rather than silently ignored.
- **Aliasing is rejected.** `from __future__ import annotations as ann` raises
    `` NotImplementedError: "The monty syntax parser does not yet support aliasing a `__future__` feature" ``.
    CPython binds `ann` to a `__future__._Feature` object; a no-op would bind nothing and surface as a `NameError`
    far from the import, so it is rejected at the import instead.
- `import __future__` (as opposed to `from __future__ import ...`) raises
    `ModuleNotFoundError`; there is no `__future__` module object.

## Module-level dunder variables

Monty has no module object and no `globals()` dict, but it exposes a fixed set
of module-level dunders so common idioms (e.g. `if __name__ == '__main__':`)
work. They are resolved on read; there is no real namespace entry behind them,
so the values built per read (`__file__`, `__annotations__`) are fresh objects
each time and `__file__ is __file__` is `False` where CPython gives `True`.

| Name              | Monty value  | CPython (script run)         |
| ----------------- | ------------ | ---------------------------- |
| `__name__`        | `'__main__'` | `'__main__'`                 |
| `__debug__`       | `True`       | `True`                       |
| `__doc__`         | `None`       | `None` or docstring `str`    |
| `__spec__`        | `None`       | `None`                       |
| `__package__`     | `None`       | `None`                       |
| `__annotations__` | empty `dict` | `NameError` (no annotations) |

In Monty `__doc__` is always `None`, since module docstrings are never
extracted, and `__annotations__` is always an empty `dict` because
module-level annotations are not stored (see [typing.md](typing.md)); CPython 3.14
instead raises `NameError` when a module has no annotations (PEP 649).

These names are **read-only**: assigning one at module or global scope (including
via `global __name__` inside a function, and augmented assignment like
`__name__ += ...`) is rejected at compile time with
`NotImplementedError: cannot reassign read-only module attribute '<name>'`.
CPython instead *allows* rebinding most of them (it is how you set a module
docstring), and rejects only `__debug__`, with a `SyntaxError`.
Deleting one of these names raises `NameError` when there is no namespace entry behind it, except `del __debug__`,
which is a `SyntaxError` as in CPython.

Binding one of these names as a **function local** is allowed (it is an
ordinary local in a separate namespace), matching CPython, except `__debug__`,
which CPython rejects everywhere with `SyntaxError` but Monty permits as a
local.

`__file__` is the final path component of the session's script name placed
under the virtual working directory the feed started in: `/main.py` by
default, `/data/main.py` when the feed's first mount is `/data`. CPython makes
the script path absolute as given, so `python src/app.py` reports
`/host/cwd/src/app.py`; Monty keeps only `app.py`, because the script name is a
host-side label that may be a host path and no host directory may leak into the
sandbox. The `monty` CLI passes its file argument as the script name, so
`monty /abs/script.py` reports `/script.py` (or `/data/script.py` under a
`/data` mount) and `monty -c` reports `/<string>` where CPython raises
`NameError`. Like the other dunders it is read-only, where CPython allows
rebinding it.

Other module dunders CPython defines (`__loader__`, `__builtins__`,
`__cached__`, `__dict__`) are not exposed; reading them falls through to the host
name lookup and ultimately raises `NameError` if unresolved. `__loader__` is
omitted because CPython always binds it to a loader *object* (never `None`), so
exposing `None` would diverge on type, and a real loader is neither available
nor safe to surface in the sandbox.

## Function objects

Functions support read-only `__name__`, `__qualname__`, `__doc__`, `__module__`, `__annotate__`, `__annotations__`,
`__defaults__`, and `__kwdefaults__` (see [typing.md](typing.md#annotations) for annotations).

Divergences from CPython:

- `__module__`: resolved on each access from the defining module's `__name__` global, rather than snapshotted at definition time.
- `__qualname__`: each nested definition's qualified name repeats the names enclosing it, so Monty limits how much of that one source may build: past four bytes per source byte plus 1 MiB, compiling raises `SyntaxError: qualified names are too long: nested definitions repeat enclosing names too often`. Source reaches it by nesting many definitions under very long names, or by repeating deep chains of nested definitions (such as `lambda: lambda: ...` many levels deep) even with short names; CPython has no such limit.
- `__defaults__` and `__kwdefaults__`: built on each access (`f.__defaults__ is f.__defaults__` is `False` when non-`None`); CPython caches them on the function object and permits assignment.
- Functions in the `os` module report `__module__ == 'os'` across all platforms rather than CPython's underlying platform module (`'posix'` or `'nt'`).
- Other native module functions report the module they are imported from where CPython reports the module that defines them: `functools.reduce`, `bisect`, `csv` and `decimal` functions give `'functools'`, `'bisect'`, `'csv'` and `'decimal'` rather than `'_functools'`, `'_bisect'`, `'_csv'` and `'_decimal'`; `asyncio.gather` gives `'asyncio'` rather than `'asyncio.tasks'`; `tomllib.loads` gives `'tomllib'` rather than `'tomllib._parser'`; `hashlib.md5` gives `'hashlib'` rather than `'_hashlib'`; and `random.random` gives `'random'` rather than `None`.
- Attributes cannot be set on functions — `fn.tag = True` raises `AttributeError: 'function' object has no attribute 'tag' and no __dict__ for setting new attributes`, and `fn.__name__ = 'x'` raises the same error naming `__name__`. Functions have no `__dict__`, so `functools.wraps` and attribute tagging have no equivalent.

## Walrus assignments in lambda defaults

Monty does not recognize a new enclosing local introduced only by a lambda default.

For example, Monty raises `SyntaxError: no binding for nonlocal 'name' found` for this code:

```python test="skip"
def outer():
    assert (lambda value=(name := 0): value)() == 0

    def inner():
        nonlocal name
        name += 1

    inner()
    return name


assert outer() == 1
```

CPython accepts this code, and `outer()` returns `1`.

## Ordering comparisons

`<`, `<=`, `>`, `>=` on operands with no defined ordering raise
`TypeError: '<' not supported between instances of '{a}' and '{b}'`, matching
CPython (int vs str, `None` vs `None`, user-class instances without comparison
dunders, etc.). Lists and tuples order lexicographically as in CPython. A `NaN`
operand is *unordered* rather than incomparable, so `float('nan') < 1` (and
every operator/direction, including two NaNs) returns `False` without raising,
also matching CPython, and likewise inside `sorted`/`min`/`max`.

One message divergence: when a **list or tuple** compares unequal only because
an *inner element* pair is unorderable (e.g. `(1, 2) < (1, 'a')`), Monty names
the outer container types (`'tuple' and 'tuple'`) where CPython names the inner
element pair (`'int' and 'str'`). Both raise `TypeError`; only the message text
differs.

One value divergence: whenever CPython compares elements *inside* a container it
shortcuts equality by **object identity** (`x is x` ⇒ equal) before falling back
to `==`. Monty has no object identity for immediate floats, so it asks `==`, and
a `NaN` is never equal to itself. Every container operation built on element
comparison therefore differs when the *same* `NaN` object appears on both sides:

| with `x = float('nan')`      | CPython | Monty        |
| ---------------------------- | ------- | ------------ |
| `(x,) == (x,)`, `[x] == [x]` | `True`  | `False`      |
| `x in [x]`                   | `True`  | `False`      |
| `[x].count(x)`               | `1`     | `0`          |
| `[x].index(x)`               | `0`     | `ValueError` |
| `[1, x] < [1, x, 3]`         | `True`  | `False`      |

`NaN` is the only practical way to reach this, being the one built-in value
unequal to itself. *Distinct* `NaN` objects agree on both
(`[1, float('nan')] < [1, float('nan'), 3]` is `False` either way), as does a
direct `x == x` (`False` on both). Named tuples inherit all of this from `tuple`.

`Counter.most_common(n)` differs the same way: CPython ranks equal counts by
tuple comparison, so the same `NaN` held as several counts can come back in
another order (`Counter(a=x, b=x, c=x).most_common(2)` is
`[('a', x), ('b', x)]` in CPython, `[('b', x), ('a', x)]` in Monty).

## Augmented assignment errors

A failed augmented assignment other than `+=` names the binary operator in its `TypeError`:
`x = None; x -= None` raises `unsupported operand type(s) for -: 'NoneType' and 'NoneType'` (CPython:
`for -=:`), and `x **= None` says `for ** or pow():` (CPython: `for **=:`).
A failed sequence repeat such as `x = [1]; x *= None` is not affected.
The in-place functions of `operator` (`operator.isub()`, `operator.imatmul()`, ...) give the same messages.

## What *does* work

- Functions (`def`, `async def`), nested functions, closures, and decorators on functions and methods.
- List / dict / set comprehensions; generator comprehensions degrade to
    lists (see above).
- `try` / `except` / `else` / `finally`, `raise ... from ...`.
- `for` / `while` / `if` / `elif` / `else`, `break`, `continue`, `pass`,
    `assert`, `global`, `nonlocal`, `return`.
- `import x`, `import x.y`, `from x import y, z as w`.
- f-strings including `=` debug specifier, `!r`/`!s`/`!a` conversions, and
    format specs.
