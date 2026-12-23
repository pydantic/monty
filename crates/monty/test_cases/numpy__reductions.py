import numpy as np

a = np.array([3, 1, 2])
f = np.array([1.5, 2.5, 3.0])
grid = np.arange(12).reshape(3, 4)

# === sum ===
assert a.sum() == 6
assert f.sum() == 7.0
assert np.sum(a) == 6
assert np.sum([1, 2, 3]) == 6
assert np.sum([1.5, 2.5]) == 4.0
assert grid.sum() == 66
assert np.array([True, True, False]).sum() == 2
assert np.zeros(0).sum() == 0.0
assert np.arange(0).sum() == 0
assert np.array([9223372036854775807, 1]).sum() == -9223372036854775808
assert grid.T.sum() == 66
assert grid[:, 1].sum() == 15
assert np.sum(5) == 5

# === sum matches NumPy's pairwise summation bit for bit ===
assert np.array([0.1] * 10).sum() == 1.0
assert (np.arange(7) * 0.1).sum() == 2.1
assert (np.arange(100) * 0.1).sum() == 495.0
assert (np.arange(1000) * 0.1).sum() == 49950.0
assert (np.arange(100000) * 0.1).sum() == 499995000.0
assert (np.arange(1, 1001) ** -1.0).sum() == 7.485470860550345
assert (np.arange(1, 100001) ** 0.5).sum() == 21082008.97391774
assert np.sqrt(np.arange(1, 130)).sum() == 982.2469261411575
assert (np.linspace(0, 1, 77) ** 2).sum() == 25.835526315789476
assert np.linspace(0.1, 7.3, 1234)[::3].sum() == 1524.3999999999999
assert np.array([1e100, 1.0, -1e100]).sum() == 0.0
assert np.array([np.inf, 1.0]).sum() == np.inf
assert np.array([np.nan, 1.0]).sum() != np.array([np.nan, 1.0]).sum()

# === mean ===
assert a.mean() == 2.0
assert f.mean() == 2.3333333333333335
assert np.mean(a) == 2.0
assert np.mean([1, 2, 3, 4]) == 2.5
assert grid.mean() == 5.5
assert np.array([True, False]).mean() == 0.5
assert (np.arange(100000) * 0.1).mean() == 4999.95
assert np.arange(100000).mean() == 49999.5
assert np.arange(1, 20001).mean() == 10000.5
assert np.mean(4) == 4.0

# === min and max ===
assert a.min() == 1
assert a.max() == 3
assert f.min() == 1.5
assert f.max() == 3.0
assert np.min(a) == 1
assert np.max(a) == 3
assert np.max([1, 5, 2]) == 5
assert grid.min() == 0
assert grid.max() == 11
assert np.array([True, False]).max() == True
assert np.array([True, False]).min() == False
assert np.array([-1.5, -3.5, -2.0]).min() == -3.5
assert np.array([-1.5, -3.5, -2.0]).max() == -1.5
assert np.array([np.inf, 1.0]).max() == np.inf
assert np.array([-np.inf, 1.0]).min() == -np.inf
assert np.arange(100)[::-1].min() == 0
assert (np.arange(100) * 1.5).max() == 148.5
assert (np.arange(101) * -1.5).min() == -150.0
assert grid.T.max() == 11

# === nan propagates through min and max ===
with_nan = np.array([3.0, np.nan, 1.0])
assert with_nan.min() != with_nan.min()
assert with_nan.max() != with_nan.max()
long_nan = np.arange(50) * np.nan
assert long_nan.max() != long_nan.max()
assert long_nan.min() != long_nan.min()
late_nan = np.array([1.0] * 40 + [np.nan])
assert late_nan.max() != late_nan.max()

# === errors ===
try:
    np.zeros(0).min()
    assert False, 'expected min of an empty array to fail'
except ValueError as exc:
    assert str(exc) == 'zero-size array to reduction operation minimum which has no identity'
try:
    np.zeros(0).max()
    assert False, 'expected max of an empty array to fail'
except ValueError as exc:
    assert str(exc) == 'zero-size array to reduction operation maximum which has no identity'

# === min and max of long arrays with infinities and nan ===
long = np.arange(100) * 1.0
assert long.min() == 0.0
assert long.max() == 99.0
with_inf = (long + 1.0) * np.array([np.inf] * 50 + [1.0] * 50)
assert with_inf.max() == np.inf
assert with_inf.min() == 51.0
assert with_inf[:50].min() == np.inf
assert (-with_inf[:50]).max() == -np.inf
with_nan = long + np.array([0.0] * 77 + [np.nan] + [0.0] * 22)
assert with_nan.min() != with_nan.min(), 'min propagates nan'
assert with_nan.max() != with_nan.max(), 'max propagates nan'
assert with_nan[:77].max() == 76.0


# === reductions along an axis ===
def grid(*shape):
    size = 1
    for dim in shape:
        size *= dim
    return ((np.arange(size) * 0.37 + 0.3) / 7).reshape(shape)


i3 = np.arange(24).reshape(2, 3, 4)
assert i3.sum(axis=0).tolist() == [[12, 14, 16, 18], [20, 22, 24, 26], [28, 30, 32, 34]]
assert i3.sum(axis=1).tolist() == [[12, 15, 18, 21], [48, 51, 54, 57]]
assert i3.sum(axis=2).tolist() == [[6, 22, 38], [54, 70, 86]]
assert i3.sum(axis=-1).tolist() == i3.sum(axis=2).tolist()
assert i3.sum(axis=-3).tolist() == i3.sum(axis=0).tolist()
assert np.sum(i3, axis=1).shape == (2, 4)
assert i3.sum(axis=0).dtype == np.int64
assert i3.min(axis=1).tolist() == [[0, 1, 2, 3], [12, 13, 14, 15]]
assert np.max(i3, axis=2).tolist() == [[3, 7, 11], [15, 19, 23]]
assert i3.mean(axis=0).tolist() == [[6.0, 7.0, 8.0, 9.0], [10.0, 11.0, 12.0, 13.0], [14.0, 15.0, 16.0, 17.0]]
assert i3.mean(axis=2).dtype == np.float64
assert np.arange(5).sum(axis=0) == 10
assert np.sum(3, axis=0) == 3

# bools count along the axis
b3 = i3 % 3 == 0
assert b3.sum(axis=2).tolist() == [[2, 1, 1], [2, 1, 1]]
assert b3.sum(axis=0).dtype == np.int64
assert b3.min(axis=0).tolist() == [[True, False, False, True], [False, False, True, False], [False, True, False, False]]
assert b3.min(axis=2).tolist() == [[False, False, False], [False, False, False]]
assert b3.max(axis=2).tolist() == [[True, True, True], [True, True, True]]
assert b3.max(axis=0).dtype == np.bool_
assert b3.mean(axis=1).tolist() == [[1 / 3, 1 / 3, 1 / 3, 1 / 3], [1 / 3, 1 / 3, 1 / 3, 1 / 3]]

# float sums add in NumPy's order, whichever way the array is laid out
g = grid(20, 20)
assert g.sum(axis=0)[:3].tolist() == [201.71428571428575, 202.77142857142857, 203.82857142857142]
assert g.sum(axis=1)[:3].tolist() == [10.9, 32.042857142857144, 53.1857142857143]
assert g.T.sum(axis=0).tolist() == g.sum(axis=1).tolist()
assert g.T.sum(axis=1).tolist() == g.sum(axis=0).tolist()
assert g[::2].sum(axis=0)[:2].tolist() == [95.57142857142857, 96.1]
assert g[:, ::-1].sum(axis=1)[:2].tolist() == [10.899999999999999, 32.042857142857144]
g3 = grid(4, 20, 20)
assert g3.sum(axis=0)[0, :2].tolist() == [127.02857142857144, 127.24000000000001]
assert g3.sum(axis=1)[0, :2].tolist() == [201.71428571428575, 202.77142857142857]
assert g3.sum(axis=2)[0, :2].tolist() == [10.9, 32.042857142857144]
assert g.mean(axis=0)[:2].tolist() == [10.085714285714287, 10.138571428571428]
assert g.mean(axis=1)[:2].tolist() == [0.545, 1.6021428571428573]
long = (np.arange(30000) % 7).reshape(3, 10000)
assert long.mean(axis=1).tolist() == [2.9994, 3.0003, 2.9998]

# nan and negative zero
f2 = np.array([[1.0, np.nan, -0.0], [np.inf, 2.0, -0.0]])
assert str(f2.min(axis=1)[1]) == '-0.0'
assert f2.max(axis=0)[0] == np.inf
assert f2.min(axis=0)[1] != f2.min(axis=0)[1], 'min along an axis propagates nan'
assert f2.max(axis=1)[0] != f2.max(axis=1)[0], 'max along an axis propagates nan'
assert str(f2.sum(axis=0)[2]) == '0.0'
assert f2.sum(axis=1)[1] == np.inf

# empty axes
assert np.zeros((0, 3)).sum(axis=0).tolist() == [0.0, 0.0, 0.0]
assert np.zeros((0, 3)).sum(axis=1).tolist() == []
assert np.zeros((0, 3), dtype=int).sum(axis=0).tolist() == [0, 0, 0]
assert np.zeros((0, 3)).min(axis=1).tolist() == []
try:
    np.zeros((0, 3)).min(axis=0)
    assert False, 'expected a zero-size error'
except ValueError as exc:
    assert str(exc) == 'zero-size array to reduction operation minimum which has no identity'
try:
    i3.sum(axis=3)
    assert False, 'expected an axis error'
except ValueError as exc:
    assert str(exc) == 'axis 3 is out of bounds for array of dimension 3'
try:
    i3.sum(axis=-4)
    assert False, 'expected an axis error'
except ValueError as exc:
    assert str(exc) == 'axis -4 is out of bounds for array of dimension 3'

# === reductions along the innermost axis of a view ===
wt = np.arange(1, 7).reshape(2, 3).T
xt = np.array([0.5, 1.0, 1.5, 2.0, 2.5, 3.0]).reshape(2, 3).T
assert xt.min(axis=1).tolist() == [0.5, 1.0, 1.5]
assert xt.max(axis=0).tolist() == [1.5, 3.0]
assert wt.sum(axis=1).tolist() == [5, 7, 9]
assert wt.max(axis=0).tolist() == [3, 6]
assert wt[:, ::-1].min(axis=1).tolist() == [1, 2, 3]

# === arrays with no elements and one enormous axis ===
wide = np.zeros((10**15, 0))
assert wide.sum(axis=0).tolist() == []
assert wide.min(axis=0).tolist() == []
assert wide.T.max(axis=1).tolist() == []
assert wide.sum() == 0.0
assert repr(wide) == 'array([], shape=(1000000000000000, 0), dtype=float64)'
assert np.zeros((5, 0)).sum(axis=1).tolist() == [0.0] * 5
try:
    np.zeros((0, 0)).min(axis=0)
    assert False, 'expected an identity error'
except ValueError as exc:
    assert str(exc) == 'zero-size array to reduction operation minimum which has no identity'
