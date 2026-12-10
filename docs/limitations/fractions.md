# `fractions` module

- `Fraction` does not inherit from `numbers.Rational`, and rational operands are limited to `int` and `Fraction`.
    The one-argument constructor and `from_number()` still accept objects with `as_integer_ratio()`, including `Decimal`.
- Comparisons with `Decimal` do not use the exact ratio: equality returns `False`, and ordering raises `TypeError`.
- Hashes of integral and exactly representable floating-point fractions match the equal Monty `int` or `float`, and can differ from CPython's hash values.
- `format()` and f-strings do not dispatch `Fraction.__format__`.
    A nonempty format specifier is applied to the string representation instead, and numeric presentation types such as `.2f` raise `ValueError`.
    Explicit calls to `Fraction.__format__` also depend on regular-expression match subscripting, which Monty does not support.
- `__slots__` does not restrict which attributes can be added to a `Fraction` instance (see [classes.md](classes.md)).
