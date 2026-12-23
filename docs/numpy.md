# NumPy

Monty bundles a native subset of [NumPy](https://numpy.org/), written in Rust: `import numpy` needs no host package and
no host call.
It follows NumPy 2 semantics: NEP 50 promotion, and NumPy 2 reprs and error messages.
Arrays hold `bool`, `int64` or `float64` elements in any number of dimensions, and their memory counts towards
`max_memory` (see [resource limits](resource-limits.md)).

=== "Python"

    ```python
    from pydantic_monty import Monty

    code = """
    import numpy as np

    prices = np.array([10.0, 12.5, 11.0, 14.0])
    returns = np.diff(prices) / prices[:-1]
    returns.round(3).tolist()
    """

    with Monty() as pool:
        with pool.checkout() as session:
            print(session.feed_run(code))
            #> [0.25, -0.12, 0.273]
    ```

=== "TypeScript"

    ```ts
    import { Monty } from '@pydantic/monty'

    const code = `
    import numpy as np

    prices = np.array([10.0, 12.5, 11.0, 14.0])
    returns = np.diff(prices) / prices[:-1]
    returns.round(3).tolist()
    `

    await using pool = await Monty.create()
    await using session = await pool.checkout()
    console.log(await session.feedRun(code))
    ```

Anything not listed here is missing from the namespace.
[The `numpy` limitations page](limitations/numpy.md) records what is missing and where the listed names differ from
NumPy.

## Functions

- Creation: `array`, `asarray`, `arange`, `linspace`, `zeros`, `ones`, `empty`, `full`, `zeros_like`, `ones_like`,
    `empty_like`, `full_like`, `eye`, `identity`.
- Elementwise functions: `sqrt`, `exp`, `expm1`, `log`, `log2`, `log10`, `log1p`, `sin`, `cos`, `tan`, `arcsin`, `arccos`,
    `arctan`, `arctan2`, `sinh`, `cosh`, `tanh`, `deg2rad`, `radians`, `rad2deg`, `degrees`, `floor`, `ceil`, `trunc`,
    `round`, `around`, `abs`, `absolute`, `sign`, `square`, `minimum`, `maximum`, `clip`, `where`, `isnan`, `isinf`,
    `isfinite`, `isclose`, `logical_and`, `logical_or`, `logical_not`, `hypot`, `nan_to_num`, `interp`.
- The operators as functions: `add`, `subtract`, `multiply`, `divide`, `true_divide`, `floor_divide`, `mod`, `remainder`,
    `power`.
- Reductions: `sum`, `mean`, `min`, `max`, `amin`, `amax`, `prod`, `std`, `var`, `all`, `any`, `argmax`, `argmin`, `median`,
    `nansum`, `nanmean`, `nanmin`, `nanmax` and `count_nonzero`, over the whole array, along one `axis` or over a
    tuple of axes, with `keepdims`; `cumsum`, `cumprod` and `average`, flattened or along one `axis`; `percentile`, `quantile`, `allclose`,
    `array_equal` and `trace` over the whole array.
- Products: `dot` and `matmul` for operands with up to two axes, `outer`, `cross`, `convolve`.
- Statistics: `bincount`, `histogram`, `cov`, `corrcoef`.
- Joining and reshaping: `concatenate`, `vstack`, `hstack`, `stack`, `column_stack`, `dstack`, `append`, `insert`,
    `delete`, `split`, `array_split`, `reshape`, `ravel`, `transpose`, `swapaxes`, `squeeze`, `expand_dims`,
    `atleast_1d`, `atleast_2d`, `broadcast_to`, `copy`.
- Rearranging: `flip`, `flipud`, `fliplr`, `roll`, `repeat`, `tile`, `pad`, `take`, `diag`, `triu`, `tril`,
    `fill_diagonal`, `meshgrid`, `diff`.
- More creation: `logspace`.
- Sorting and searching: `sort`, `argsort`, `lexsort`, `unique`, `nonzero`, `flatnonzero`, `argwhere`,
    `searchsorted`, `digitize`, `isin`, `unravel_index`, and `where` with one argument.
- Linear algebra, in the `numpy.linalg` submodule: `norm`.
- Inspection: `shape`, `size`, `ndim`.
- Random numbers, in the `numpy.random` submodule: `seed`, `rand`, `randn`, `randint`, `random`, `random_sample`,
    `uniform`, `normal`, `standard_normal`, `choice`, `shuffle`, `permutation`, `default_rng`, and the classes
    `RandomState` and `Generator` (see [random numbers](limitations/numpy.md#random-numbers)).
- Types: `ndarray`, `dtype`, `float64`, `int64`, `bool_`.
- Constants: `pi`, `e`, `inf`, `nan`, `newaxis`.

## Arrays

An `ndarray` supports:

- the attributes `shape`, `ndim`, `size`, `dtype`, `itemsize`, `nbytes` and `T`;
- the methods `sum`, `mean`, `min`, `max`, `prod`, `std`, `var`, `all`, `any`, `argmax`, `argmin`, `cumsum`, `cumprod`, `clip`, `round`,
    `dot`, `tolist`, `item`, `fill`, `copy`, `astype`, `reshape`, `ravel`, `flatten`, `transpose`, `swapaxes`, `squeeze`, `sort`,
    `argsort`, `nonzero`, `repeat`, `take`, `searchsorted` and `trace`;
- `+ - * / // % **`, `& | ^ ~`, unary `-`, `+` and `abs()`, the six comparisons, and `@` between arrays of one or two axes, with
    broadcasting, between arrays and with Python numbers, lists and tuples;
- the in-place forms `+= -= *= /= //= %= **= &= |= ^=`;
- indexing and item assignment with integers, slices, `...` and `None`, with a boolean mask of the array's shape or
    a 1-D one selecting rows, with an integer array or a list of positions along the first axis, and with 1-D
    index arrays inside a tuple (`a[rows, columns]`, `a[:, columns]`, `a[mask, 1]`);
- views: a slice, `a.T`, `transpose`, `swapaxes`, `squeeze`, `expand_dims`, `flip`, `flipud`, `fliplr`, the parts
    of a `split`, `atleast_1d` or `atleast_2d` of an array, and a `reshape` or `ravel` that needs no copy share
    the array's elements, as in NumPy;
- `len()`, iteration, `in`, `repr()`, `str()`, `bool()` of a one-element array, and `float()` / `int()` of a 0-d array.
