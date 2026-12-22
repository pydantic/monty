# `numpy` module

Monty bundles a native subset of [NumPy](https://numpy.org/), following NumPy 2 semantics: NEP 50 promotion,
NumPy 2 reprs and error messages.
Arrays hold `bool`, `int64` or `float64` elements in any number of dimensions.
Array memory counts towards `max_memory`.

## Names defined

- Creation: `array`, `asarray`, `arange`, `zeros`, `ones`, `full`, `linspace`.
- Elementwise functions: `sqrt`, `exp`, `expm1`, `log`, `log2`, `log10`, `log1p`, `sin`, `cos`, `tan`, `arcsin`, `arccos`,
    `arctan`, `sinh`, `cosh`, `tanh`, `floor`, `ceil`, `trunc`, `abs`, `absolute`, `minimum`, `maximum`.
- Reductions: `sum`, `mean`, `min` and `max`, over the whole array or along one `axis`, and `dot` for 1-D operands.
- Types: `ndarray`, `dtype`, `float64`, `int64`, `bool_`.
- Constants: `pi`, `e`, `inf`, `nan`, `newaxis`.

An `ndarray` supports:

- the attributes `shape`, `ndim`, `size`, `dtype`, `itemsize`, `nbytes` and `T`;
- the methods `sum`, `mean`, `min`, `max`, `dot`, `tolist`, `copy`, `astype` and `reshape`;
- `+ - * / // % **`, `& | ^ ~`, unary `-`, `+` and `abs()`, the six comparisons, and `@` between 1-D arrays, with
    broadcasting, between arrays and with Python numbers, lists and tuples;
- the in-place forms `+= -= *= /= //= %= **= &= |= ^=`;
- indexing and item assignment with integers, slices, `...`, `None` and a boolean mask of the array's shape;
- views: a slice, `a.T` and a `reshape` that needs no copy share the array's elements, as in NumPy;
- `len()`, iteration, `in`, `repr()`, `str()`, `bool()` of a one-element array, and `float()` / `int()` of a 0-d array.

Everything else is missing from the namespace, so it fails type checking as well as raising `AttributeError` at runtime.
That includes `numpy.random`, `numpy.linalg`, `numpy.fft`, the manipulation functions (`concatenate`, `stack`,
`where`, `sort`, `unique`, ...) and the other array methods (`flatten`, `ravel`, `item`, `argmax`, `any`, `all`, ...).

## Not implemented

- **Other dtypes.**
    Asking for `int32`, `float32`, `uint8`, `complex128`, `str`, `object` or another unsupported dtype raises
    `NotImplementedError: numpy: dtype '<name>' is not supported`.
    `np.array` of strings or other objects raises `NotImplementedError`, where NumPy builds a string or object array.
- **A tuple of axes** (`a.sum(axis=(0, 1))`) raises `NotImplementedError`; `axis` takes one int or `None`.
    `keepdims`, `dtype`, `out`, `initial` and `where` are rejected as unexpected keyword arguments.
- **`out=` and `where=`** on the elementwise functions, and every other ufunc feature (`np.add.reduce`, `np.add.at`).
- **Indexing with an integer array or a list** (`a[[0, 2]]`, `a[np.array([0, 2])]`) and with a `bool` scalar raises
    `NotImplementedError`.
    A boolean mask must have the array's full shape, and `a[mask] = values` takes a scalar or a 1-D sequence.
- **`dot`, `@` and `ndarray.dot` on anything but two 1-D operands** raise `NotImplementedError`.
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
    `sum` and `mean` add in NumPy's order and match it exactly, with or without `axis`, as do `+ - * /`, `sqrt`,
    `floor`, `ceil`, `trunc`, `minimum` and `maximum`.
- **A missing argument to `array`, `asarray`, `arange`, `zeros` or `full` is reported as `(pos 1)`**, counting from one;
    NumPy counts from zero.
- **An `axis` out of range raises `ValueError`** with NumPy's message; NumPy raises `numpy.exceptions.AxisError`, a
    subclass of both `ValueError` and `IndexError`.
- **Casting `nan`, `inf` or an out-of-range float to `int64`** gives 0 or the nearest representable integer; NumPy's
    result is platform-dependent.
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
