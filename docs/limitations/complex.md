# `complex`

Monty implements the `complex` type: imaginary literals (`2j`), the `complex()` constructor including its string
form, arithmetic with CPython 3.14's mixed-mode rules, `abs()`, `==` and `hash()` across the numeric tower, the
`real`, `imag` and `conjugate()` members, `complex.from_number()`, and the format mini-language.
A `complex` crosses the host boundary as a Python `complex` and as a `{ __monty_type__: 'Complex', real, imag }`
marker in JavaScript.

## Construction

- **`complex(obj)` on a class instance** never calls `__complex__`, `__float__` or `__index__`;
    it raises `TypeError: complex() argument must be a string or a number, not X`, as `float()` and `int()` do
    (see [classes.md](classes.md)).

## Members

- **`complex.real` and `complex.imag`** return a fresh member descriptor on each class lookup.
    `complex.real.__get__(z)` reads `z.real`, but `complex.real is complex.real` is `False`.
    See [descriptor limitations](classes.md#descriptor-limitations) for calls on the descriptor type.
- **Dunder methods** such as `z.__abs__()` or `z.__complex__()` raise `AttributeError`; use `abs(z)` and `complex(z)`.

## Operators

- **`hash(z)`** differs from CPython's value unless `z` equals a `bool` or a small `int`, because the parts hash
    with Monty's float algorithm (see [builtins.md](builtins.md)); it always agrees with the hash of an equal `int` or
    `float`, so mixed-type dict keys behave.
- **Repeating a sequence by a complex** (`[1] * 1j`, `1j * 'a'`, `(1,) * 1j`) raises
    `TypeError: unsupported operand type(s) for *: 'list' and 'complex'` naming the two operand types;
    CPython says `can't multiply sequence by non-int of type 'complex'` (see [collections.md](collections.md)).
