# String formatting

Monty implements CPython's format mini-language for f-string
interpolations, `str.format()` replacement fields and the `format()`
builtin. `str.format()` supports
positional and keyword fields, automatic and manual numbering, attribute and
item access, `!s` / `!r` / `!a` conversions, nested replacement fields in
format specs, and escaped braces.

Attribute access is limited to lookups that complete inside the sandbox.
If a replacement field needs a host operation, such as
`'{0.environ}'.format(os)`, Monty raises
`NotImplementedError: str.format attribute access cannot suspend` instead of
returning the attribute as CPython does.

## Printf-style `%` formatting

`str % args` and `bytes % args` implement CPython's printf-style directives:
`%s`, `%r`, `%a`, `%c`, `%d` / `%i` / `%u`, `%o`, `%x` / `%X`, `%e` / `%E`,
`%f` / `%F`, `%g` / `%G` and `%%` (plus `%b` for `bytes`), with the `-`, `+`,
space, `#` and `0` flags, a width and precision given literally or as `*`
arguments, `%(key)s` mapping lookups, and the ignored `h` / `l` / `L` length
modifiers. The divergences:

- **`bytes` `%s` / `%b` accept only `bytes` and `bytearray`.** CPython also accepts `memoryview` operands.
    Monty does not call `__bytes__`, so `b'%s' % obj` raises
    `TypeError: %b requires a bytes-like object, or an object that implements __bytes__, not 'C'`
    even when `C` defines `__bytes__`.

- **Operands are coerced through `__index__` only.** A class that defines just
    `__int__` raises `TypeError: %d format: a real number is required, not C`
    where CPython would call it; likewise one defining just `__float__` under
    `%f` raises `must be real number, not C`.

- **A user class is never a mapping.** CPython lets `%(key)s` index any object
    with `__getitem__` and skips the leftover-arguments check for it; Monty
    recognises only `dict` (and its `collections` subclasses), `list`, `bytes`
    and `range`, so `'%(k)s' % instance` raises
    `TypeError: format requires a mapping` and `'abc' % instance` raises
    `not all arguments converted during string formatting`.

- **`%c` rejects surrogate code points.** `'%c' % 0xD800` raises
    `OverflowError: %c arg not in range(0x110000)`, the same error as an
    out-of-range code point, because Monty strings cannot hold lone surrogates
    (CPython returns `'\ud800'`).

## Custom `__format__`

When f-strings, `str.format()`, `str.format_map()` or `format()` call a user-defined `__format__`, the method
[cannot suspend](classes.md) on an external or OS call.

If a class has no `__format__`, Monty applies the spec to `str(obj)`, so `f'{obj:>10}'` pads the string.
CPython raises `TypeError: unsupported format string passed to Foo.__format__` for a non-empty spec.
Monty does not expose `object.__format__` directly.

## The `n` type uses the C locale only

`n` always behaves as in the C/POSIX locale (Monty has no locale support):
like `d` for integers and `g` for floats, with no digit grouping. CPython
under a grouping locale would insert locale-specific separators; Monty never
does.

## `repr` of non-printable Unicode

Monty and CPython can disagree on which code points `repr()` escapes.
This can happen when a code point's category differs between [Unicode versions](unicodedata.md#behavioural-notes).

## Width / precision bounds

Monty parses widths and precisions as unsigned integers of the platform's pointer size.
CPython uses the signed `Py_ssize_t` range.
Very large widths or precisions can exceed the session's [memory limit](../resource-limits.md#memory).
