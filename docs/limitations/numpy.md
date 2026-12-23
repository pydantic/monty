# `numpy` module

Monty bundles a native subset of [NumPy](https://numpy.org/), following NumPy 2 semantics: NEP 50 promotion,
NumPy 2 reprs and error messages.
Arrays hold `bool`, `int64` or `float64` elements in any number of dimensions.
Array memory counts towards `max_memory`.

## Names defined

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
    `RandomState` and `Generator` (see [random numbers](#random-numbers)).
- Types: `ndarray`, `dtype`, `float64`, `int64`, `bool_`.
- Constants: `pi`, `e`, `inf`, `nan`, `newaxis`.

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

Everything else is missing from the namespace, so it fails type checking as well as raising `AttributeError` at runtime.
That includes `numpy.fft`, `numpy.testing`, the rest of `numpy.linalg` (`solve`, `inv`, `det`, ...), other
functions (`einsum`, `errstate`, `r_`, `c_`, `triu_indices`, `take_along_axis`, ...), the methods of
the ufuncs (`np.maximum.accumulate`, `np.add.at`) and other array methods (`view`, `flat`, `diagonal`, ...).

## Random numbers

Every `numpy.random` generator is the MT19937 generator behind [`random`](random.md), and takes its first state the
same way: OS entropy by default, or the session's `random_start` policy (see [entropy](random.md#entropy)).
The module functions share one generator, separate from `random`'s; each `RandomState` and `Generator` has its own.
Under a configured session seed, the module generator and each unseeded instance take successive states derived
from it, which are reproducible and distinct.
The generators are session state: they persist across `feed_run` calls and are included in a dump.
Returned to the host, a generator arrives as its `repr()` string (see [host-values.md](host-values.md)).

- **A seeded `RandomState` stream is NumPy's.**
    After `np.random.seed(n)` or `RandomState(n)`, `rand`, `random`, `random_sample`, `randint`, `shuffle`,
    `permutation` and `choice` return the values NumPy returns.
    `randn`, `normal`, `standard_normal` and `uniform` with bounds can differ from NumPy in the last bit.
- **A `Generator` stream is not NumPy's.**
    `default_rng(n)` is reproducible, but NumPy's `Generator` uses PCG64 and other algorithms, so the values differ.
    Its repr is `Generator(MT19937)`.
- **A `Generator` has only** `random`, `integers`, `uniform`, `normal`, `standard_normal`, `choice`, `shuffle` and
    `permutation`; a `RandomState` has the module's functions.
    `Generator` cannot be called, and `default_rng` and `seed` take an int or `None`, not a sequence or a
    `SeedSequence`.
- **Every other distribution** (`poisson`, `binomial`, `exponential`, `gamma`, `beta`, `multivariate_normal`, ...),
    `get_state`, `set_state` and `bytes` are missing.
- **Distribution parameters must be single numbers**: `np.random.uniform([1, 2], 3)` and array bounds for `randint`
    raise `NotImplementedError`, as does a `dtype` other than `int64` for `randint` and `integers`.
- **`choice` without replacement does not take `p`**, and takes no `axis` or `shuffle`.
    One draw from a list or tuple returns that item unchanged, so `np.random.choice(['a', 'b'])` works although
    string arrays do not, and `np.random.choice(['a', 'b'], 2)` raises `NotImplementedError`.
- **`shuffle` reorders a list or an array**; another mutable sequence raises `TypeError`.
- **`np.random.seed` with a value that is not an int** raises
    `TypeError: seed must be an int or None, not '<type>'`; NumPy's message describes a failed cast.
- **`copy.copy` of a `RandomState` is independent of the original**; in NumPy the two share one stream.
- **`type(rs)` reads `numpy.random.RandomState`** and `type(rng)` `numpy.random.Generator`, without NumPy's private
    module names (`numpy.random.mtrand.RandomState`).

## Not implemented

- **Other dtypes.**
    Asking for `int32`, `float32`, `uint8`, `complex128`, `str`, `object` or another unsupported dtype raises
    `NotImplementedError: numpy: dtype '<name>' is not supported`.
    `np.array` of strings or other objects raises `NotImplementedError`, where NumPy builds a string or object array.
- **`dtype`, `out`, `initial` and `where` on the reductions** are rejected as unexpected keyword arguments, and an
    empty tuple of axes raises `NotImplementedError`.
    `keepdims` is taken by keyword only.
- **`percentile` and `quantile` along an axis**, and a weighted `average` along an axis of an array with several,
    raise `NotImplementedError`. They interpolate linearly; `method` is not accepted.
- **The new functions take a narrower set of arguments.** These raise `NotImplementedError`:
    `repeat` with a count for each element, `roll` and `expand_dims` with several axes, `pad` with a mode other
    than `'constant'` or `'edge'`, `insert` before anything but one int index of a flattened or 1-D array, `take`
    and `delete` with an index array of more than one dimension, `cross` of 2-component vectors, `trace` and
    `fill_diagonal` of anything but a 2-D array, `triu` and `tril` of a 1-D array, `lexsort` with keys that are not
    1-D, `histogram` with a named bin rule, `convolve` of two `bool` arrays, and `linalg.norm` with an `ord` other
    than `None`, `1`, `2`, `inf`, `-inf` or `'fro'`, or with an `ord` and no `axis`, or two axes, for a matrix.
    Their other keywords (`out`, `dtype`, `prepend`, `density`, `rowvar`, `ddof`, `sorter`, ...) are
    rejected with `TypeError`.
- **`broadcast_to` returns a new array**; NumPy returns a read-only view. `diag` of a 2-D array is likewise a copy.
- **`meshgrid` takes `indexing` only**, and `unique` works on the flattened array (`axis` is not accepted).
- **`fill_diagonal` takes one number**, and `nan_to_num` always returns a new array, whatever `copy` says.
- **`sort`, `argsort` and `ndarray.sort` take no `kind` or `order`.**
- **Arguments NumPy accepts that are rejected**: `order` on `ravel`, `flatten`, `reshape`, `copy` and the `*_like`
    functions; `shape` on the `*_like` functions; an index on `item`; `dtype` and `out` on
    `concatenate`; `equal_nan` on `array_equal`.
- **Most functions take their leading arguments by position only.**
    `np.all(a=a)`, `np.reshape(a, shape=(3, 2))`, `np.transpose(a, axes=(1, 0))`, `np.eye(N=2)`, `np.identity(n=2)`,
    `np.dot(a=x, b=y)` and `np.isclose(a=x, b=y)` raise `TypeError`; `np.sum`, `np.mean`, `np.min` and `np.max` do
    accept `a=`.
    Later options (`axis`, `ddof`, `decimals`, `rtol`, `atol`, `equal_nan`, `k`, `dtype`, `fill_value`) are taken
    by keyword.
    `clip` takes its bounds by position, as `a_min` and `a_max`, or as `min` and `max`.
- **The arrays to join must be in a list or tuple**; `np.concatenate(a)` on a 2-D array raises `NotImplementedError`.
    `atleast_1d` and `atleast_2d` take one argument.
- **Rounding integers to a negative number of decimals** (`np.round(ints, -1)`) and **`np.square` of a `bool` array**
    raise `NotImplementedError`.
- **`out=` and `where=`** on the elementwise functions, and every other ufunc feature (`np.add.reduce`, `np.add.at`).
- **Index arrays inside a tuple must have one dimension**: a list, an int array or a boolean mask over its axis.
    `np.newaxis` beside one, and an int or another index array separated from it by a slice (`a[0, :, [1, 2]]`),
    raise `NotImplementedError`, as do assignment through an index array with more than one dimension and
    indexing with a `bool` scalar.
    A boolean mask must have the array's full shape or be 1-D over its first axis, and a full-shape
    `a[mask] = values` takes a scalar or a 1-D sequence.
- **`amin` and `amax` are `min` and `max`**: an argument error names `min()` or `max()`.
    `np.linalg.norm.__module__` is `'numpy'`, where NumPy reports `'numpy.linalg'`.
- **`dot`, `matmul`, `@` and `ndarray.dot` with an operand of more than two axes** raise `NotImplementedError`.
    `@` and `matmul` are `np.dot`: they report mismatched shapes with its message and accept a scalar operand,
    which NumPy rejects.
- **`//`, `%` and `**` between two `bool` arrays** raise `NotImplementedError`; NumPy returns `int8`.
- **`np.array` arguments other than `object` and `dtype`** (`copy`, `order`, `ndmin`, ...), and `np.asarray` always
    copies.
- **`ndarray` cannot be called or subclassed**, and `__array__` / `__array_ufunc__` on other objects are not consulted.

## Differences from NumPy

- **Scalars are Python scalars.**
    Indexing an element, a reduction and an operation on 0-d arrays return a Python `bool`, `int` or `float`, where
    NumPy returns `np.bool`, `np.int64` or `np.float64`.
    So `repr(a[0])` is `'1'` rather than `'np.int64(1)'`, `a.sum().item()` raises `AttributeError`,
    `type(a[0]) is int`, arithmetic on such a value does not wrap at 64 bits, and dividing one by zero raises
    `ZeroDivisionError`.
- **`np.float64(x)`, `np.int64(x)` and `np.bool_(x)` return Python scalars**, so `isinstance(x, np.float64)` is
    always `False`.
    They are accepted wherever a dtype is, and compare equal to the matching `dtype`.
- **Views have no `base` or `flags` attribute**, so code cannot ask whether an array owns its elements.
- **Assigning a value that is not a number or a sequence of numbers** raises
    `TypeError: cannot assign a '<type>' object to array elements`; NumPy's exception and message depend on the dtype.
- **No warnings.**
    Division by zero, overflow and invalid values produce `inf`, `nan` or a wrapped integer silently, where NumPy also
    emits a `RuntimeWarning`.
- **The float functions (`np.sqrt`, `np.sin`, `np.exp`, ...) of a `bool` array return `float64`**; NumPy returns `float16`.
- **The float functions other than `sqrt`, `**` with a general exponent and float `dot` can differ from NumPy in the
    last bit**, because NumPy uses its own vectorised routines and BLAS.
    The same goes for what is built on a product: `convolve`, `cov`, `corrcoef` and `linalg.norm` without an axis.
    `interp` can differ too: NumPy's build fuses the multiply and add on some processors.
    `sum`, `mean`, `std`, `var`, `prod`, `cumsum` and `cumprod` follow NumPy's order and match it exactly, with or without
    one `axis` (over a tuple of axes the float ones can differ in the last bit), as do `+ - * /`, `sqrt`, `floor`, `ceil`, `trunc`, `round`, `minimum` and `maximum`.
- **`argsort` keeps equal elements in their original order**, as NumPy does with `kind='stable'`; NumPy's default
    sort may order them differently.
- **`np.empty` and `np.empty_like` return zeros**; NumPy leaves the elements uninitialised.
- **`np.round` of a `bool` array returns it unchanged**; NumPy returns `float16`.
- **Indexing with a list of floats** raises `IndexError: arrays used as indices must be of integer (or boolean) type`,
    the message NumPy gives for a float array; for a list NumPy's message is `only integers, slices ...`.
- **`argmax` and `argmin` accept a tuple of axes** and index into those axes flattened together; NumPy raises `TypeError`.
- **`np.sort` of a 0-d array returns a one-element array**; NumPy raises `AxisError`.
- **`np.clip(a, 1)` clips from below only**; NumPy's function requires both bounds, though `a.clip(1)` does the same.
- **A missing argument to `array`, `asarray`, `arange`, `zeros` or `full` is reported by its position counting from
    one**: `np.zeros()` names `(pos 1)` and `np.full(3)` `(pos 2)`; NumPy counts from zero.
- **An `axis` out of range raises `ValueError`** with NumPy's message; NumPy raises `numpy.exceptions.AxisError`, a
    subclass of both `ValueError` and `IndexError`.
- **Casting `nan`, `inf` or an out-of-range float to `int64`** gives 0 or the nearest representable integer; NumPy's
    result is platform-dependent.
    Assigning such a Python float into an `int64` array raises `ValueError` or `OverflowError`, as in NumPy.
- **A Python `int` outside the `int64` range** raises `OverflowError: Python int too large to convert to C long`
    in every position; NumPy builds a `uint64` or object array from one, and compares one with an array.
- **Ragged input** raises `ValueError: setting an array element with a sequence. The requested array has an inhomogeneous shape.`, without the detected shape NumPy appends.
- **`type(a.dtype)` is `numpy.dtype`**, not `numpy.dtypes.Int64DType`, and a `dtype` has only `name`, `kind` and
    `itemsize`.
- **`float(a)` and `int(a)` need a 0-d array**, as in NumPy 2.5; earlier NumPy 2 releases accept any one-element
    array with a `DeprecationWarning`.
- **An array returned to the host arrives as its `repr()` string** (see [host-values.md](host-values.md)).
    Call `.tolist()` to return the data.
- **The functions carry none of the attributes NumPy's ufuncs and functions have**, as on other native modules
    (see [modules.md](modules.md)).
