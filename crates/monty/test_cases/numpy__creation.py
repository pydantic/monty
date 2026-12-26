import sys

import numpy as np

# === array from lists ===
assert repr(np.array([1, 2, 3])) == 'array([1, 2, 3])'
assert repr(np.array([1.5, 2, 3])) == 'array([1.5, 2. , 3. ])'
assert repr(np.array([True, False])) == 'array([ True, False])'
assert repr(np.array([True, 2])) == 'array([1, 2])'
assert repr(np.array([True, 2.5])) == 'array([1. , 2.5])'
assert repr(np.array((1, 2))) == 'array([1, 2])'
assert repr(np.array([[1, 2], [3, 4]])) == 'array([[1, 2],\n       [3, 4]])'
assert repr(np.array([(1, 2.5), (3, 4)])) == 'array([[1. , 2.5],\n       [3. , 4. ]])'
assert np.array([[[1], [2]], [[3], [4]]]).shape == (2, 2, 1)

# === array from scalars and arrays ===
assert repr(np.array(5)) == 'array(5)'
assert repr(np.array(1.5)) == 'array(1.5)'
assert np.array(5).shape == ()
assert np.array(5).ndim == 0
source = np.array([1, 2, 3])
copied = np.array(source)
assert copied is not source
assert repr(copied) == 'array([1, 2, 3])'
assert repr(np.array([np.array([1, 2]), np.array([3, 4])])) == 'array([[1, 2],\n       [3, 4]])'
assert repr(np.array([np.array([1, 2]), [3.5, 4]])) == 'array([[1. , 2. ],\n       [3.5, 4. ]])'

# === empty arrays ===
assert repr(np.array([])) == 'array([], dtype=float64)'
assert np.array([]).shape == (0,)
assert np.array([[], []]).shape == (2, 0)
assert repr(np.array([[], []])) == 'array([], shape=(2, 0), dtype=float64)'

# === dtype argument ===
assert repr(np.array([1, 2], dtype=float)) == 'array([1., 2.])'
assert repr(np.array([1, 2], dtype=np.float64)) == 'array([1., 2.])'
assert repr(np.array([1, 2], dtype='float64')) == 'array([1., 2.])'
assert repr(np.array([1.9, -2.9], dtype=int)) == 'array([ 1, -2])'
assert repr(np.array([0, 3], dtype=bool)) == 'array([False,  True])'
assert repr(np.array([1, 0], dtype=np.bool_)) == 'array([ True, False])'
assert repr(np.array([1.5], dtype='f8')) == 'array([1.5])'
assert repr(np.array([1, 2], dtype='i8')) == 'array([1, 2])'
assert repr(np.array([1, 2], dtype=np.dtype('float64'))) == 'array([1., 2.])'

# === asarray ===
assert repr(np.asarray([1, 2])) == 'array([1, 2])'
assert repr(np.asarray((1.5, 2))) == 'array([1.5, 2. ])'

# === arange ===
assert repr(np.arange(5)) == 'array([0, 1, 2, 3, 4])'
assert repr(np.arange(2, 5)) == 'array([2, 3, 4])'
assert repr(np.arange(1, 10, 3)) == 'array([1, 4, 7])'
assert repr(np.arange(5, 0, -2)) == 'array([5, 3, 1])'
assert repr(np.arange(0)) == 'array([], dtype=int64)'
assert repr(np.arange(5, 2)) == 'array([], dtype=int64)'
assert repr(np.arange(0, 1, 0.25)) == 'array([0.  , 0.25, 0.5 , 0.75])'
assert repr(np.arange(3.0)) == 'array([0., 1., 2.])'
assert repr(np.arange(0.5, 3)) == 'array([0.5, 1.5, 2.5])'
assert repr(np.arange(3, dtype=float)) == 'array([0., 1., 2.])'
assert repr(np.arange(1, 2, 0.3)) == 'array([1. , 1.3, 1.6, 1.9])'
assert np.arange(0, 1, 0.1).shape == (10,)

# === zeros, ones, full ===
assert repr(np.zeros(3)) == 'array([0., 0., 0.])'
assert repr(np.zeros((2, 2))) == 'array([[0., 0.],\n       [0., 0.]])'
assert repr(np.zeros([2, 1])) == 'array([[0.],\n       [0.]])'
assert repr(np.zeros(2, dtype=int)) == 'array([0, 0])'
assert repr(np.zeros(2, dtype=bool)) == 'array([False, False])'
assert repr(np.ones(2)) == 'array([1., 1.])'
assert repr(np.ones((1, 2), dtype=np.int64)) == 'array([[1, 1]])'
assert repr(np.ones(2, dtype=bool)) == 'array([ True,  True])'
assert repr(np.full(3, 7)) == 'array([7, 7, 7])'
assert repr(np.full((2, 2), 1.5)) == 'array([[1.5, 1.5],\n       [1.5, 1.5]])'
assert repr(np.full(2, True)) == 'array([ True,  True])'
assert repr(np.full(2, 7, dtype=float)) == 'array([7., 7.])'
assert repr(np.zeros(0)) == 'array([], dtype=float64)'
assert np.zeros((3, 0, 2)).shape == (3, 0, 2)
assert np.zeros((3, 0, 2)).size == 0

# === linspace ===
assert repr(np.linspace(0, 1, 5)) == 'array([0.  , 0.25, 0.5 , 0.75, 1.  ])'
assert repr(np.linspace(0, 1, 4, endpoint=False)) == 'array([0.  , 0.25, 0.5 , 0.75])'
assert repr(np.linspace(1, 1, 3)) == 'array([1., 1., 1.])'
assert repr(np.linspace(5, 6, 1)) == 'array([5.])'
assert repr(np.linspace(0, 1, 0)) == 'array([], dtype=float64)'
assert np.linspace(0, 1).shape == (50,)
assert repr(np.linspace(0, 10, num=3)) == 'array([ 0.,  5., 10.])'
assert np.linspace(0, 1, 7).tolist() == [
    0.0,
    0.16666666666666666,
    0.3333333333333333,
    0.5,
    0.6666666666666666,
    0.8333333333333333,
    1.0,
]
assert np.linspace(-1, 1, 11).tolist()[3] == -0.3999999999999999

# === constants ===
assert np.pi == 3.141592653589793
assert np.e == 2.718281828459045
assert np.inf == float('inf')
assert np.nan != np.nan
assert np.newaxis is None

# === attributes ===
grid = np.array([[1, 2, 3], [4, 5, 6]])
assert grid.shape == (2, 3)
assert grid.ndim == 2
assert grid.size == 6
assert len(grid) == 2
assert grid.itemsize == 8
assert grid.nbytes == 48
assert np.array([True, False]).itemsize == 1
assert np.array([True, False]).nbytes == 2

# === dtype objects ===
assert repr(grid.dtype) == "dtype('int64')"
assert str(grid.dtype) == 'int64'
assert str(np.zeros(1).dtype) == 'float64'
assert str(np.array([True]).dtype) == 'bool'
assert grid.dtype == np.int64
assert grid.dtype == 'int64'
assert grid.dtype == int
assert grid.dtype != np.float64
assert grid.dtype != 'float64'
assert np.zeros(1).dtype == float
assert np.zeros(1).dtype == np.float64
assert np.array([True]).dtype == bool
assert np.array([True]).dtype == np.bool_
assert grid.dtype.name == 'int64'
assert grid.dtype.kind == 'i'
assert grid.dtype.itemsize == 8
assert np.zeros(1).dtype.kind == 'f'
assert np.array([True]).dtype.kind == 'b'
assert np.dtype('float64') == np.float64
assert np.dtype(float) == np.dtype('f8')
assert np.dtype(int) == np.int64
assert grid.dtype == grid.dtype
assert {grid.dtype: 1}[np.dtype('int64')] == 1

# === scalar type constructors ===
assert np.float64(3) == 3.0
assert np.int64(3.7) == 3
assert np.float64('1.5') == 1.5

# === tolist, copy, astype ===
assert grid.tolist() == [[1, 2, 3], [4, 5, 6]]
assert np.array([1.5, 2.5]).tolist() == [1.5, 2.5]
assert np.array([True, False]).tolist() == [True, False]
assert np.array(5).tolist() == 5
assert np.zeros((2, 0)).tolist() == [[], []]
duplicate = grid.copy()
assert duplicate is not grid
assert repr(duplicate) == repr(grid)
assert repr(grid.astype(float)) == 'array([[1., 2., 3.],\n       [4., 5., 6.]])'
assert repr(np.array([1.9, -1.9]).astype(int)) == 'array([ 1, -1])'
assert repr(np.array([0.0, 2.5]).astype(bool)) == 'array([False,  True])'
assert repr(np.array([True, False]).astype(int)) == 'array([1, 0])'
assert repr(grid.astype('float64')) == 'array([[1., 2., 3.],\n       [4., 5., 6.]])'
assert grid.astype(np.int64) is not grid

# === reshape and transpose ===
flat = np.arange(6)
assert repr(flat.reshape(2, 3)) == 'array([[0, 1, 2],\n       [3, 4, 5]])'
assert repr(flat.reshape((3, 2))) == 'array([[0, 1],\n       [2, 3],\n       [4, 5]])'
assert repr(flat.reshape(-1, 2)) == 'array([[0, 1],\n       [2, 3],\n       [4, 5]])'
assert repr(flat.reshape(2, -1)) == 'array([[0, 1, 2],\n       [3, 4, 5]])'
assert flat.reshape(-1).shape == (6,)
assert flat.reshape(1, 6, 1).shape == (1, 6, 1)
assert flat.reshape([2, 3]).shape == (2, 3)
assert repr(grid.T) == 'array([[1, 4],\n       [2, 5],\n       [3, 6]])'
assert grid.T.shape == (3, 2)
assert repr(grid.T.reshape(6)) == 'array([1, 4, 2, 5, 3, 6])'
assert repr(flat.T) == 'array([0, 1, 2, 3, 4, 5])'

# === copy module ===
import copy

shallow = copy.copy(grid)
assert shallow is not grid
assert repr(shallow) == repr(grid)
assert repr(copy.deepcopy(grid)) == repr(grid)

# === arange edge cases ===
assert np.arange(0.0, 1.0, float('inf')).tolist() == [0.0]
assert np.arange(0.0, 1.0, float('-inf')).tolist() == []
assert np.arange(1e308, 1.1e308, 1e308).tolist() == [1e308]
assert np.arange(0.1, 1.0, 0.3).tolist() == [0.1, 0.4, 0.7000000000000001]
# with a dtype the step is taken between the first two converted elements
assert np.arange(0, 5, 0.5, dtype=int).tolist() == [0] * 10
assert np.arange(0.5, 5, 1.5, dtype=int).tolist() == [0, 2, 4]
assert np.arange(-2.5, 3, 1.25, dtype=int).tolist() == [-2, -1, 0, 1, 2]
assert repr(np.arange(1, 4, dtype=float)) == 'array([1., 2., 3.])'
assert np.arange(5, None).tolist() == [0, 1, 2, 3, 4]

# === at most 64 dimensions ===
assert np.zeros((1,) * 64).ndim == 64
for build in (
    lambda: np.zeros((1,) * 65),
    lambda: np.full((1,) * 65, 1),
    lambda: np.zeros(1).reshape((1,) * 65),
):
    try:
        build()
        assert False, 'expected a dimension error'
    except ValueError as exc:
        assert str(exc) == 'maximum supported dimension for an ndarray is currently 64, found 65'
deep = np.zeros((1,) * 64)
try:
    deep[None]
    assert False, 'expected a dimension error'
except IndexError as exc:
    assert str(exc) == 'number of dimensions must be within [0, 64], indexing result would have 65'
assert repr(np.zeros((1,) * 30)) == 'array(' + '[' * 30 + '0.' + ']' * 30 + ')'
assert str(np.arange(3).reshape((1,) * 39 + (3,))) == '[' * 40 + '0\n' + ' ' * 40 + '1\n' + ' ' * 40 + '2' + ']' * 40

# === module attributes and argument errors ===
assert 'array' in np.__all__
try:
    np.ones()
    assert False, 'expected a TypeError'
except TypeError as exc:
    assert str(exc) == "ones() missing 1 required positional argument: 'shape'"

# === empty, zeros_like, ones_like, empty_like and full_like ===
src = np.arange(6).reshape(2, 3)
assert np.empty(3).shape == (3,)
assert np.empty((2, 2), dtype=int).dtype == np.int64
assert np.empty(3).dtype == np.float64
assert np.empty(0).tolist() == []
assert np.zeros_like(src).tolist() == [[0, 0, 0], [0, 0, 0]]
assert np.zeros_like(src).dtype == np.int64
assert np.ones_like(src).tolist() == [[1, 1, 1], [1, 1, 1]]
assert np.ones_like(src * 0.5).tolist() == [[1.0, 1.0, 1.0], [1.0, 1.0, 1.0]]
assert np.ones_like(src, dtype=float).tolist() == [[1.0, 1.0, 1.0], [1.0, 1.0, 1.0]]
assert np.ones_like(src, dtype=float).dtype == np.float64
assert np.empty_like(src).shape == (2, 3)
assert np.empty_like(src).dtype == np.int64
assert np.full_like(src, 7).tolist() == [[7, 7, 7], [7, 7, 7]]
assert np.full_like(src, 7.9).tolist() == [[7, 7, 7], [7, 7, 7]]
assert np.full_like(src, 7.9, dtype=float).tolist() == [[7.9, 7.9, 7.9], [7.9, 7.9, 7.9]]
assert np.full_like(src, fill_value=2).tolist() == [[2, 2, 2], [2, 2, 2]]
assert np.zeros_like([1.5, 2]).tolist() == [0.0, 0.0]
assert np.zeros_like([1.5, 2]).dtype == np.float64
assert np.ones_like(3) == 1
assert np.zeros_like(src > 2).tolist() == [[False, False, False], [False, False, False]]
assert np.zeros_like(src.T).shape == (3, 2)
try:
    np.zeros_like()
    assert False, 'expected a missing argument'
except TypeError as exc:
    assert str(exc) == "zeros_like() missing 1 required positional argument: 'a'"
try:
    np.full_like(src)
    assert False, 'expected a missing fill value'
except TypeError as exc:
    assert str(exc) == "full_like() missing 1 required positional argument: 'fill_value'"

# === eye and identity ===
assert np.eye(3).tolist() == [[1.0, 0.0, 0.0], [0.0, 1.0, 0.0], [0.0, 0.0, 1.0]]
assert np.eye(3).dtype == np.float64
assert np.eye(2, 3).tolist() == [[1.0, 0.0, 0.0], [0.0, 1.0, 0.0]]
assert np.eye(3, 2).tolist() == [[1.0, 0.0], [0.0, 1.0], [0.0, 0.0]]
assert np.eye(3, k=1).tolist() == [[0.0, 1.0, 0.0], [0.0, 0.0, 1.0], [0.0, 0.0, 0.0]]
assert np.eye(3, k=-1).tolist() == [[0.0, 0.0, 0.0], [1.0, 0.0, 0.0], [0.0, 1.0, 0.0]]
assert np.eye(3, 3, -2, dtype=int).tolist() == [[0, 0, 0], [0, 0, 0], [1, 0, 0]]
assert np.eye(2, dtype=bool).tolist() == [[True, False], [False, True]]
assert np.eye(3, k=5).tolist() == [[0.0, 0.0, 0.0], [0.0, 0.0, 0.0], [0.0, 0.0, 0.0]]
assert np.eye(0).tolist() == []
assert np.eye(1).tolist() == [[1.0]]
assert np.identity(2).tolist() == [[1.0, 0.0], [0.0, 1.0]]
assert np.identity(2, dtype=int).tolist() == [[1, 0], [0, 1]]
assert np.identity(3).dtype == np.float64
assert np.identity(0).shape == (0, 0)
try:
    np.eye(-1)
    assert False, 'expected a negative dimension to fail'
except ValueError as exc:
    assert str(exc) == 'negative dimensions are not allowed'
try:
    np.eye(2.5)
    assert False, 'expected a float dimension to fail'
except TypeError as exc:
    assert str(exc) == "'float' object cannot be interpreted as an integer"

# === dtype aliases of int64 ===
assert np.zeros(1, dtype='longlong').dtype == np.int64
# a C long is 32 bits on Windows, where NumPy's 'long' is int32
if sys.platform != 'win32':
    assert np.zeros(1, dtype='long').dtype == np.int64

# === eye with a diagonal off the array ===
assert np.eye(2, 1, k=2**62).tolist() == [[0.0], [0.0]]
assert np.eye(2, 1, k=-(2**62)).tolist() == [[0.0], [0.0]]
assert np.eye(3, 0).shape == (3, 0)
assert np.eye(0, 3).shape == (0, 3)
assert np.eye(2, 3, k=-1).tolist() == [[0.0, 0.0, 0.0], [1.0, 0.0, 0.0]]
assert np.eye(3, 2, k=1).tolist() == [[0.0, 1.0], [0.0, 0.0], [0.0, 0.0]]
assert np.zeros_like(a=np.arange(2)).tolist() == [0, 0]

# === np.int64 of an int outside its range ===
try:
    np.int64(2**70)
    assert False, 'expected an int too large for int64 to fail'
except OverflowError as exc:
    if sys.platform == 'win32':
        assert str(exc) == 'int too big to convert'
    else:
        assert str(exc) == 'Python int too large to convert to C long'
assert np.int64(2**62) == 2**62

# === no route to more than 64 dimensions ===
many = np.zeros((1,) * 64)
try:
    np.broadcast_to(np.zeros(1), (1,) * 65)
    assert False, 'expected a dimension error'
except ValueError as exc:
    assert str(exc) == 'maximum supported dimension for an ndarray is currently 64, found 65'
try:
    many[np.zeros((1, 1), dtype=int)]
    assert False, 'expected a dimension error'
except IndexError as exc:
    assert str(exc) == 'number of dimensions must be within [0, 64], indexing result would have 65'
try:
    np.array([many])
    assert False, 'expected a dimension error'
except ValueError as exc:
    assert (
        str(exc)
        == 'setting an array element with a sequence. The requested array would exceed the maximum number of dimension of 64.'
    )
assert many[np.zeros(1, dtype=int)].ndim == 64

# === a range is array-like ===
assert np.array(range(3)).tolist() == [0, 1, 2]
assert np.array(range(5, 0, -2), dtype=float).tolist() == [5.0, 3.0, 1.0]
assert np.asarray(range(0)).dtype == np.float64
assert (np.arange(3) == range(3)).tolist() == [True, True, True]
assert (np.arange(3) + range(3)).tolist() == [0, 2, 4]
assert np.sum(range(4)) == 6
filled = np.zeros(3, dtype=int)
filled[:] = range(3)
assert filled.tolist() == [0, 1, 2]
assert np.array([range(3)]).tolist() == [[0, 1, 2]]
assert np.array([range(3), [1, 2, 3]]).tolist() == [[0, 1, 2], [1, 2, 3]]
assert np.array([[range(2)], [range(2)]]).shape == (2, 1, 2)
assert np.array([range(0)]).shape == (1, 0)

# === np.array with dtype=int checks each float of a sequence ===
for build, error, message in [
    (lambda: np.array([np.inf], dtype=int), OverflowError, 'cannot convert float infinity to integer'),
    (lambda: np.array([[1.5, np.nan]], dtype=int), ValueError, 'cannot convert float NaN to integer'),
    (lambda: np.asarray((1, -np.inf), dtype=np.int64), OverflowError, 'cannot convert float infinity to integer'),
]:
    try:
        build()
        assert False, 'expected the conversion to fail'
    except error as exc:
        assert str(exc) == message
assert np.array([1.5, -2.5], dtype=int).tolist() == [1, -2]

# === bytes of an array is its elements' memory ===
assert bytes(np.array([1.0, 2.0])) == b'\x00\x00\x00\x00\x00\x00\xf0?\x00\x00\x00\x00\x00\x00\x00@'
assert bytes(np.array([[1, -2]])) == b'\x01' + b'\x00' * 7 + b'\xfe' + b'\xff' * 7
assert bytes(np.array([True, False])) == b'\x01\x00'
assert bytes(np.arange(4)[::-2]) == b'\x03' + b'\x00' * 7 + b'\x01' + b'\x00' * 7
assert bytes(np.array([])) == b''
assert bytearray(np.array([1, 2])) == bytearray(b'\x01' + b'\x00' * 7 + b'\x02' + b'\x00' * 7)
grown = bytearray(b'ab')
grown.extend(np.array([True, False]))
assert grown == bytearray(b'ab\x01\x00')
