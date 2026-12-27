import numpy as np

a = np.array([1, 2, 3])
f = np.array([1.5, 2.5, 3.5])
m = np.array([True, False, True])

# === array with scalar ===
assert repr(a + 1) == 'array([2, 3, 4])'
assert repr(1 + a) == 'array([2, 3, 4])'
assert repr(a - 1) == 'array([0, 1, 2])'
assert repr(10 - a) == 'array([9, 8, 7])'
assert repr(a * 2) == 'array([2, 4, 6])'
assert repr(2 * a) == 'array([2, 4, 6])'
assert repr(a / 2) == 'array([0.5, 1. , 1.5])'
assert repr(6 / a) == 'array([6., 3., 2.])'
assert repr(a // 2) == 'array([0, 1, 1])'
assert repr(7 // a) == 'array([7, 3, 2])'
assert repr(a % 2) == 'array([1, 0, 1])'
assert repr(7 % a) == 'array([0, 1, 1])'
assert repr(a**2) == 'array([1, 4, 9])'
assert repr(2**a) == 'array([2, 4, 8])'
assert repr(-a) == 'array([-1, -2, -3])'
assert repr(+a) == 'array([1, 2, 3])'
assert repr(abs(-a)) == 'array([1, 2, 3])'

# === promotion with Python scalars ===
assert repr(a + 1.5) == 'array([2.5, 3.5, 4.5])'
assert repr(a * 1.0) == 'array([1., 2., 3.])'
assert repr(a + True) == 'array([2, 3, 4])'
assert repr(f + 1) == 'array([2.5, 3.5, 4.5])'
assert repr(m + 1) == 'array([2, 1, 2])'
assert repr(m * 2.5) == 'array([2.5, 0. , 2.5])'
assert (a + 1).dtype == np.int64
assert (a + 1.0).dtype == np.float64
assert (a / 1).dtype == np.float64
assert (m + m).dtype == np.bool_
assert (m + 1).dtype == np.int64

# === array with array ===
assert repr(a + a) == 'array([2, 4, 6])'
assert repr(a + f) == 'array([2.5, 4.5, 6.5])'
assert repr(f - a) == 'array([0.5, 0.5, 0.5])'
assert repr(a * f) == 'array([ 1.5,  5. , 10.5])'
assert repr(a / a) == 'array([1., 1., 1.])'
assert repr(f // a) == 'array([1., 1., 1.])'
assert repr(f % a) == 'array([0.5, 0.5, 0.5])'
assert repr(a**a) == 'array([ 1,  4, 27])'
assert repr(a + m) == 'array([2, 2, 4])'
assert repr(m + m) == 'array([ True, False,  True])'
assert repr(m * m) == 'array([ True, False,  True])'
assert repr(m / np.array([True, True, True])) == 'array([1., 0., 1.])'

# === lists and tuples as operands ===
assert repr(a + [10, 20, 30]) == 'array([11, 22, 33])'
assert repr([10, 20, 30] + a) == 'array([11, 22, 33])'
assert repr(a * (1.5, 2, 3)) == 'array([1.5, 4. , 9. ])'

# === broadcasting ===
grid = np.array([[1, 2, 3], [4, 5, 6]])
assert repr(grid + a) == 'array([[2, 4, 6],\n       [5, 7, 9]])'
assert repr(a + grid) == 'array([[2, 4, 6],\n       [5, 7, 9]])'
column = np.array([[10], [20]])
assert repr(grid + column) == 'array([[11, 12, 13],\n       [24, 25, 26]])'
assert repr(column + a) == 'array([[11, 12, 13],\n       [21, 22, 23]])'
assert (grid[:, None, :] - grid[None, :, :]).shape == (2, 2, 3)
assert repr(grid * np.array([2])) == 'array([[ 2,  4,  6],\n       [ 8, 10, 12]])'
assert repr(grid + np.array(1)) == 'array([[2, 3, 4],\n       [5, 6, 7]])'
assert (np.zeros((3, 1)) + np.zeros((1, 4))).shape == (3, 4)
assert (np.zeros((0, 3)) + np.zeros(3)).shape == (0, 3)

# === integer semantics ===
big = np.array([9223372036854775807])
assert repr(big + 1) == 'array([-9223372036854775808])'
assert repr(np.array([7, -7, 7, -7]) // np.array([2, 2, -2, -2])) == 'array([ 3, -4, -4,  3])'
assert repr(np.array([7, -7, 7, -7]) % np.array([2, 2, -2, -2])) == 'array([ 1,  1, -1, -1])'
assert repr(np.array([2, 3]) ** np.array([10, 3])) == 'array([1024,   27])'
assert repr(np.array([2]) ** 62) == 'array([4611686018427387904])'
assert repr(np.array([2]) ** 64) == 'array([0])'
assert repr(np.array([5, 6]) ** 0) == 'array([1, 1])'

# === float semantics ===
assert repr(np.array([7.5, -7.5]) // 2) == 'array([ 3., -4.])'
assert repr(np.array([7.5, -7.5]) % 2) == 'array([1.5, 0.5])'
assert repr(np.array([7.5, -7.5]) % -2) == 'array([-0.5, -1.5])'
assert repr(np.array([4.0, 9.0]) ** 0.5) == 'array([2., 3.])'
assert repr(np.array([4.0, 9.0]) ** 2) == 'array([16., 81.])'
assert repr(np.array([4.0, 8.0]) ** -1) == 'array([0.25 , 0.125])'
assert repr(np.array([2.0, 3.0]) ** 3) == 'array([ 8., 27.])'
assert repr(np.array([2.0, 3.0]) ** np.array([2, 0.5])) == 'array([4.        , 1.73205081])'
assert repr(np.array([1.0, 2.0]) ** 0) == 'array([1., 1.])'

# === bitwise and logical operators ===
assert repr(m & np.array([True, True, False])) == 'array([ True, False, False])'
assert repr(m | np.array([False, False, False])) == 'array([ True, False,  True])'
assert repr(m ^ np.array([True, True, True])) == 'array([False,  True, False])'
assert repr(~m) == 'array([False,  True, False])'
assert repr(m & True) == 'array([ True, False,  True])'
assert repr(True & m) == 'array([ True, False,  True])'
assert repr(a & 1) == 'array([1, 0, 1])'
assert repr(a | 4) == 'array([5, 6, 7])'
assert repr(a ^ a) == 'array([0, 0, 0])'
assert repr(~a) == 'array([-2, -3, -4])'
assert repr((a > 1) & (a < 3)) == 'array([False,  True, False])'
assert repr((a < 2) | (a > 2)) == 'array([ True, False,  True])'

# === comparisons ===
assert repr(a > 1) == 'array([False,  True,  True])'
assert repr(a >= 2) == 'array([False,  True,  True])'
assert repr(a < 2) == 'array([ True, False, False])'
assert repr(a <= 2) == 'array([ True,  True, False])'
assert repr(a == 2) == 'array([False,  True, False])'
assert repr(a != 2) == 'array([ True, False,  True])'
assert repr(2 < a) == 'array([False, False,  True])'
assert repr(2 == a) == 'array([False,  True, False])'
assert repr(a == a) == 'array([ True,  True,  True])'
assert repr(a < f) == 'array([ True,  True,  True])'
assert repr(a == np.array([1.0, 2.5, 3.0])) == 'array([ True, False,  True])'
assert repr(a > 1.5) == 'array([False,  True,  True])'
assert repr(m == True) == 'array([ True, False,  True])'
assert repr(grid > a) == 'array([[False, False, False],\n       [ True,  True,  True]])'
assert repr(a == [1, 0, 3]) == 'array([ True, False,  True])'
assert repr(np.array([np.nan, 1.0]) == np.array([np.nan, 1.0])) == 'array([False,  True])'

# === 0-d results are scalars ===
assert np.array(2) + np.array(3) == 5
assert np.array(2.5) * 2 == 5.0
assert (np.array(2) > 1) == True

# === elementwise functions ===
assert repr(np.sqrt(np.array([4.0, 9.0]))) == 'array([2., 3.])'
assert repr(np.sqrt(np.array([4, 9]))) == 'array([2., 3.])'
assert repr(np.sqrt([1, 4])) == 'array([1., 2.])'
assert np.sqrt(16) == 4.0
assert repr(np.sqrt(np.array([[1.0, 4.0], [9.0, 16.0]]))) == 'array([[1., 2.],\n       [3., 4.]])'
assert repr(np.exp(np.array([0.0, 1.0]))) == 'array([1.        , 2.71828183])'
assert repr(np.log(np.array([1.0, np.e]))) == 'array([0., 1.])'
assert np.exp(0) == 1.0
assert repr(np.abs(np.array([-1, 2, -3]))) == 'array([1, 2, 3])'
assert repr(np.abs(np.array([-1.5, 2.5]))) == 'array([1.5, 2.5])'
assert repr(np.absolute([-1, 1])) == 'array([1, 1])'
assert np.abs(-2.5) == 2.5

# === in-place operators keep identity ===
alias = target = np.array([1.0, 2.0, 3.0])
target += 1
target *= 2
target -= 1
target /= 2
assert alias is target
assert repr(alias) == 'array([1.5, 2.5, 3.5])'
target **= 2
target //= 1
target %= 5
assert repr(alias) == 'array([2., 1., 2.])'
ints = same = np.arange(4)
ints += 10
ints *= 2
ints //= 3
ints %= 5
ints **= 2
assert same is ints
assert repr(same) == 'array([1, 4, 9, 9])'
ints &= 5
ints |= 8
ints ^= 1
assert repr(same) == 'array([ 8, 13,  8,  8])'
flags = np.array([True, False])
flags &= np.array([True, True])
flags |= False
assert repr(flags) == 'array([ True, False])'
wide = np.zeros((2, 3))
wide += np.array([1, 2, 3])
assert repr(wide) == 'array([[1., 2., 3.],\n       [1., 2., 3.]])'

# === in-place operators that cannot keep the dtype or shape ===
try:
    ints /= 2
    assert False, 'expected int /= to fail'
except TypeError as exc:
    assert (
        str(exc)
        == "Cannot cast ufunc 'divide' output from dtype('float64') to dtype('int64') with casting rule 'same_kind'"
    )
try:
    ints += 1.5
    assert False, 'expected int += float to fail'
except TypeError as exc:
    assert (
        str(exc)
        == "Cannot cast ufunc 'add' output from dtype('float64') to dtype('int64') with casting rule 'same_kind'"
    )
try:
    ints += np.zeros((2, 4), dtype=int)
    assert False, 'expected a growing += to fail'
except ValueError as exc:
    assert str(exc) == "non-broadcastable output operand with shape (4,) doesn't match the broadcast shape (2,4)"
assert repr(same) == 'array([ 8, 13,  8,  8])'

# === dot and matmul ===
assert np.dot(a, a) == 14
assert a @ a == 14
assert a.dot(a) == 14
assert np.dot(a, f) == 17.0
assert np.dot([1, 2], [3, 4]) == 11
assert a @ [1, 1, 1] == 6
assert [1, 1, 1] @ a == 6
assert np.dot(np.array([True, False]), np.array([True, True])) == True

# === errors ===
try:
    a + np.array([1, 2])
    assert False, 'expected a broadcast error'
except ValueError as exc:
    assert str(exc) == 'operands could not be broadcast together with shapes (3,) (2,) '
try:
    grid + np.zeros((3, 2))
    assert False, 'expected a broadcast error'
except ValueError as exc:
    assert str(exc) == 'operands could not be broadcast together with shapes (2,3) (3,2) '
try:
    np.array([2]) ** -1
    assert False, 'expected a negative power error'
except ValueError as exc:
    assert str(exc) == 'Integers to negative integer powers are not allowed.'
try:
    -m
    assert False, 'expected boolean negative to fail'
except TypeError as exc:
    assert (
        str(exc)
        == 'The numpy boolean negative, the `-` operator, is not supported, use the `~` operator or the logical_not function instead.'
    )
try:
    m - m
    assert False, 'expected boolean subtract to fail'
except TypeError as exc:
    assert (
        str(exc)
        == 'numpy boolean subtract, the `-` operator, is not supported, use the bitwise_xor, the `^` operator, or the logical_xor function instead.'
    )
try:
    f & 1
    assert False, 'expected float & to fail'
except TypeError as exc:
    assert (
        str(exc)
        == "ufunc 'bitwise_and' not supported for the input types, and the inputs could not be safely coerced to any supported types according to the casting rule ''safe''"
    )
try:
    ~f
    assert False, 'expected float ~ to fail'
except TypeError as exc:
    assert (
        str(exc)
        == "ufunc 'invert' not supported for the input types, and the inputs could not be safely coerced to any supported types according to the casting rule ''safe''"
    )
try:
    np.dot(a, np.array([1, 2]))
    assert False, 'expected a dot shape error'
except ValueError as exc:
    assert str(exc) == 'shapes (3,) and (2,) not aligned: 3 (dim 0) != 2 (dim 0)'
try:
    bool(a)
    assert False, 'expected an ambiguous truth value'
except ValueError as exc:
    assert str(exc) == 'The truth value of an array with more than one element is ambiguous. Use a.any() or a.all()'
assert bool(np.array([1])) is True
assert bool(np.array([0.0])) is False

# === stepped operands ===
u = np.arange(10) * 1.0
v = np.arange(10) * 10.0
assert (u[::2] + v[::2]).tolist() == [0.0, 22.0, 44.0, 66.0, 88.0]
assert (u[::2] + v[1::2]).tolist() == [10.0, 32.0, 54.0, 76.0, 98.0]
assert (u[::3] * 2.0).tolist() == [0.0, 6.0, 12.0, 18.0]
assert (1.0 - u[1::4]).tolist() == [0.0, -4.0, -8.0]
assert (u[::2] - v[:5]).tolist() == [0.0, -8.0, -16.0, -24.0, -32.0]
assert (v[5:] / u[1::2]).tolist() == [50.0, 20.0, 14.0, 80.0 / 7.0, 10.0]
assert (u[::2] + v[::3][:4].sum()).tolist() == [180.0, 182.0, 184.0, 186.0, 188.0]
assert (u[::-2] + v[::2]).tolist() == [9.0, 27.0, 45.0, 63.0, 81.0]
assert (u[::2] > v[::5][0]).tolist() == [False, True, True, True, True]
ints = np.arange(10)
assert (ints[::3] ** ints[:4]).tolist() == [1, 3, 36, 729]
assert (ints[::2] + u[::2]).tolist() == [0.0, 4.0, 8.0, 12.0, 16.0]
assert (ints[9:10] + ints[::5]).tolist() == [9, 14]

# === operands converted or gathered for the operation ===
w = np.arange(1, 7)
x = np.array([0.5, 1.0, 1.5, 2.0, 2.5, 3.0])
wt = w.reshape(2, 3).T
xt = x.reshape(2, 3).T
xs = x.reshape(3, 2)
assert (w - x).tolist() == [0.5, 1.0, 1.5, 2.0, 2.5, 3.0]
assert (x - w).tolist() == [-0.5, -1.0, -1.5, -2.0, -2.5, -3.0]
assert (w / x).tolist() == [2.0, 2.0, 2.0, 2.0, 2.0, 2.0]
assert (x // w).tolist() == [0.0, 0.0, 0.0, 0.0, 0.0, 0.0]
assert (w - 0.5).tolist() == [0.5, 1.5, 2.5, 3.5, 4.5, 5.5]
assert (0.5 - w).tolist() == [-0.5, -1.5, -2.5, -3.5, -4.5, -5.5]
assert (w > x).tolist() == [True, True, True, True, True, True]
assert (x >= w).tolist() == [False, False, False, False, False, False]
assert (wt - xs).tolist() == [[0.5, 3.0], [0.5, 3.0], [0.5, 3.0]]
assert (xt - xs).tolist() == [[0.0, 1.0], [-0.5, 0.5], [-1.0, 0.0]]
assert (xs - xt).tolist() == [[0.0, -1.0], [0.5, -0.5], [1.0, 0.0]]
assert (xt - 1).tolist() == [[-0.5, 1.0], [0.0, 1.5], [0.5, 2.0]]
assert (1 - xt).tolist() == [[0.5, -1.0], [0.0, -1.5], [-0.5, -2.0]]
assert (xt**wt).tolist() == [[0.5, 16.0], [1.0, 97.65625], [3.375, 729.0]]
assert (wt**2).tolist() == [[1, 16], [4, 25], [9, 36]]
assert (-xt).tolist() == [[-0.5, -2.0], [-1.0, -2.5], [-1.5, -3.0]]
assert np.sqrt(w * w).tolist() == [1.0, 2.0, 3.0, 4.0, 5.0, 6.0]
assert np.floor(xt).tolist() == [[0.0, 2.0], [1.0, 2.0], [1.0, 3.0]]
assert abs(-wt).tolist() == [[1, 4], [2, 5], [3, 6]]
# the operands are unchanged
assert w.tolist() == [1, 2, 3, 4, 5, 6]
assert x.tolist() == [0.5, 1.0, 1.5, 2.0, 2.5, 3.0]

# === matrix products ===
ma = np.arange(6).reshape(2, 3)
mb = np.arange(12).reshape(3, 4) * 0.5
assert (ma @ mb).tolist() == [[10.0, 11.5, 13.0, 14.5], [28.0, 34.0, 40.0, 46.0]]
assert np.dot(ma, mb).shape == (2, 4)
assert ma.dot(mb).dtype == np.float64
assert (ma @ np.array([1, 2, 3])).tolist() == [8, 26]
assert (np.array([1.5, -2.0]) @ ma).tolist() == [-6.0, -6.5, -7.0]
assert (ma @ ma.T).tolist() == [[5, 14], [14, 50]]
assert (ma.T @ ma).tolist() == [[9, 12, 15], [12, 17, 22], [15, 22, 29]]
assert (ma[:, ::2] @ ma[:, ::2].T).tolist() == [[4, 10], [10, 34]]
assert (ma @ [[1], [2], [3]]).tolist() == [[8], [26]]
assert ([[1, 2], [3, 4]] @ ma).tolist() == [[6, 9, 12], [12, 19, 26]]
assert (np.array([[True, False], [False, False]]) @ np.array([[True], [True]])).tolist() == [[True], [False]]
assert (np.array([[2**62, 2**62]]) @ np.array([2, 2])).tolist() == [0]
assert (np.zeros((2, 0)) @ np.zeros((0, 3))).tolist() == [[0.0, 0.0, 0.0], [0.0, 0.0, 0.0]]
assert (np.zeros((0, 3)) @ np.zeros((3, 2))).shape == (0, 2)
assert (np.zeros((2, 0)) @ np.zeros(0)).tolist() == [0.0, 0.0]
for left, right, message in [
    (ma, ma, 'shapes (2,3) and (2,3) not aligned: 3 (dim 1) != 2 (dim 0)'),
    (ma, np.array([1.5, -2.0]), 'shapes (2,3) and (2,) not aligned: 3 (dim 1) != 2 (dim 0)'),
    (np.array([1, 2, 3]), ma, 'shapes (3,) and (2,3) not aligned: 3 (dim 0) != 2 (dim 0)'),
]:
    try:
        np.dot(left, right)
        assert False, 'expected misaligned shapes to fail'
    except ValueError as exc:
        assert str(exc) == message

# === dot with a scalar, matmul and clip by keyword ===
assert np.dot(2, np.arange(3)).tolist() == [0, 2, 4]
assert np.dot(np.arange(3), 2.5).tolist() == [0.0, 2.5, 5.0]
assert np.dot(3, 4) == 12
assert np.arange(3).dot(2).tolist() == [0, 2, 4]
assert np.dot(np.arange(4).reshape(2, 2), 3).tolist() == [[0, 3], [6, 9]]
dm = np.array([[1, 2], [3, 4]])
assert np.matmul(dm, dm).tolist() == [[7, 10], [15, 22]]
assert np.matmul(dm, [1, 1]).tolist() == [3, 7]
assert np.clip(np.arange(6), a_min=2, a_max=4).tolist() == [2, 2, 2, 3, 4, 4]
assert np.clip(np.arange(6), 2, 4).tolist() == [2, 2, 2, 3, 4, 4]
assert np.clip(np.arange(6), min=2, max=4).tolist() == [2, 2, 2, 3, 4, 4]
assert np.clip(np.arange(6), a_min=None, a_max=3).tolist() == [0, 1, 2, 3, 3, 3]
assert np.clip(np.arange(6), 4, None).tolist() == [4, 4, 4, 4, 4, 5]
assert np.clip(7, 0, 5) == 5
try:
    np.clip(np.arange(5), 1, 3, min=2)
    assert False, 'expected both spellings of a bound to fail'
except ValueError as exc:
    assert str(exc) == 'Passing `min` or `max` keyword argument when `a_min` and `a_max` are provided is forbidden.'
assert np.clip(np.arange(5), min=1, max=3).tolist() == [1, 1, 2, 3, 3]
