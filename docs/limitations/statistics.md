# `statistics` module

- `harmonic_mean()` accepts `int`, `float`, `Fraction` and `Decimal` for its single-element, unweighted case; it does not recognize the `numbers.Real` ABC.
- `mode()` and `multimode()` of unhashable data raise `Counter`'s message, which differs from CPython's (see [collections.md](collections.md)).
- `StatisticsError` is an alias for `ValueError` because Monty does not support [subclassing exceptions](exceptions.md).
    Catching it catches any `ValueError`.
    Native statistics functions restored from older dumps still raise the original `StatisticsError` subtype.
- Functions returned by `kde()` and `kde_random()` have no generated docstrings.
    `NormalDist.samples()` and `kde_random()` use Monty's [random module](random.md), so their seeded sequences need not match CPython's.
- `NormalDist` instances allow additional attributes because Monty does not enforce `__slots__` (see [classes.md](classes.md)).
