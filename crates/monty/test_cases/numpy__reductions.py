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

# === all and any ===
t = np.array([3, -1, 0, 7])
tm = np.arange(12).reshape(3, 4)
tf = np.array([0.5, float('nan'), 0.0])
assert np.all(t) == False
assert np.any(t) == True
assert t.all() == False
assert t.any() == True
assert ((t > -5).all()) == True
assert ((t > 100).any()) == False
assert np.all(tf) == False
assert tf[:2].all() == True
assert np.any([0, 0.0, False]) == False
assert np.all([]) == True
assert np.any([]) == False
assert np.all(5) == True
assert np.any(0) == False
assert (tm > 3).all(axis=0).tolist() == [False, False, False, False]
assert (tm > 3).all(axis=1).tolist() == [False, True, True]
assert (tm > 8).any(axis=0).tolist() == [False, True, True, True]
assert np.any(tm > 8, axis=1).tolist() == [False, False, True]
assert tm.all(axis=0).tolist() == [False, True, True, True]
assert tm.T.any(axis=-1).tolist() == [True, True, True, True]
assert tm.all(axis=0).dtype == np.bool_
assert np.zeros((0, 3)).all(axis=0).tolist() == [True, True, True]
assert np.zeros((0, 3)).any(axis=0).tolist() == [False, False, False]
assert np.zeros((0, 3)).all(axis=1).tolist() == []
try:
    t.all(axis=1)
    assert False, 'expected an axis error'
except ValueError as exc:
    assert str(exc) == 'axis 1 is out of bounds for array of dimension 1'

# === prod ===
assert np.prod(t[:2]) == -3
assert t.prod() == 0
assert np.prod([1.5, 2.0, 4.0]) == 12.0
assert np.array([1.1, 1.2, 1.3, 1.4, 1.5, 1.6, 1.7, 1.8, 1.9]).prod() == 33.52212864
assert np.array([True, False]).prod() == 0
assert np.prod([]) == 1.0
assert np.prod(np.arange(1, 30)) == -7055958792655077376
assert tm.prod(axis=0).tolist() == [0, 45, 120, 231]
assert (tm * 1.5).prod(axis=1).tolist() == [0.0, 4252.5, 40095.0]
assert tm.T.prod(axis=0).tolist() == [0, 840, 7920]
assert np.zeros((0, 3)).prod(axis=0).tolist() == [1.0, 1.0, 1.0]
assert np.prod(tm[:, 1:3], axis=-1).tolist() == [2, 30, 90]
assert tm.prod(axis=0).dtype == np.int64

# === std and var ===
g = np.arange(1, 211).reshape(14, 15) / 7.0
assert np.std(t) == 3.112474899497183
assert np.var(t) == 9.6875
assert t.std() == 3.112474899497183
assert t.var() == 9.6875
assert np.std(t, ddof=1) == 3.593976442141304
assert np.var(t, ddof=1) == 12.916666666666666
assert np.var([1.5, 2.5, 4.0]) == 1.0555555555555556
assert np.std(np.array([True, False, True])) == 0.4714045207910317
assert np.var(5) == 0.0
assert tm.var(axis=0).tolist() == [10.666666666666666, 10.666666666666666, 10.666666666666666, 10.666666666666666]
assert tm.std(axis=1).tolist() == [1.118033988749895, 1.118033988749895, 1.118033988749895]
assert np.var(tm, axis=1, ddof=1).tolist() == [1.6666666666666667, 1.6666666666666667, 1.6666666666666667]
assert tm.var(axis=-1).tolist() == [1.25, 1.25, 1.25]
assert g.std() == 8.660155848466463
assert g.var() == 74.99829931972789
assert (g.var(axis=0)[:3]).tolist() == [74.61734693877553, 74.61734693877553, 74.61734693877551]
assert (g.std(axis=1)[:3]).tolist() == [0.6172133998483676, 0.6172133998483678, 0.6172133998483676]
assert (g.T.std(axis=0)[:3]).tolist() == [0.6172133998483676, 0.6172133998483678, 0.6172133998483676]
assert (g.T.var(axis=1)[:3]).tolist() == [74.61734693877553, 74.61734693877553, 74.61734693877551]
assert g.T.var() == 74.99829931972789
assert (g[::2].std(axis=0)[:2]).tolist() == [8.571428571428571, 8.571428571428571]
assert (g[:, ::-1].var(axis=1)[:2]).tolist() == [0.38095238095238104, 0.38095238095238104]
assert g[::-1].std() == 8.660155848466463
assert (g.std(axis=0, ddof=1)[:2]).tolist() == [8.964214570007954, 8.964214570007954]
assert np.std(g, axis=0).dtype == np.float64
try:
    np.var(tm, axis=2)
    assert False, 'expected an axis error'
except ValueError as exc:
    assert str(exc) == 'axis 2 is out of bounds for array of dimension 2'

# === argmax and argmin ===
assert np.argmax(t) == 3
assert np.argmin(t) == 1
assert t.argmax() == 3
assert t.argmin() == 1
assert np.argmax([1, 5, 5, 2]) == 1
assert np.argmin([4, 1, 1]) == 1
assert tf.argmax() == 1
assert tf.argmin() == 1
assert np.array([False, True, True]).argmax() == 1
assert np.argmax(7) == 0
assert tm.argmax() == 11
assert tm.T.argmax() == 11
assert (tm % 5).argmin() == 0
assert tm.argmax(axis=0).tolist() == [2, 2, 2, 2]
assert tm.argmax(axis=1).tolist() == [3, 3, 3]
assert (tm % 3).argmin(axis=1).tolist() == [0, 2, 1]
assert (tm % 5).argmax(axis=0).tolist() == [1, 2, 0, 0]
assert np.argmax(tm * 1.5, axis=-1).tolist() == [3, 3, 3]
assert tm.T.argmin(axis=1).tolist() == [0, 0, 0, 0]
assert tm.argmax(axis=0).dtype == np.int64
try:
    np.argmax([])
    assert False, 'expected an empty argmax to fail'
except ValueError as exc:
    assert str(exc) == 'attempt to get argmax of an empty sequence'
try:
    np.argmin(np.zeros((2, 0)), axis=1)
    assert False, 'expected an empty argmin to fail'
except ValueError as exc:
    assert str(exc) == 'attempt to get argmin of an empty sequence'

# === cumsum ===
assert np.cumsum(t).tolist() == [3, 2, 2, 9]
assert t.cumsum().tolist() == [3, 2, 2, 9]
assert np.cumsum([0.5, 0.25, 0.125]).tolist() == [0.5, 0.75, 0.875]
assert tm.cumsum().tolist() == [0, 1, 3, 6, 10, 15, 21, 28, 36, 45, 55, 66]
assert tm.T.cumsum().tolist() == [0, 4, 12, 13, 18, 27, 29, 35, 45, 48, 55, 66]
assert np.array([True, True, False]).cumsum().tolist() == [1, 2, 2]
assert t.cumsum(axis=0).tolist() == [3, 2, 2, 9]
assert np.cumsum(t, axis=-1).tolist() == [3, 2, 2, 9]
assert np.cumsum(5).tolist() == [5]
assert np.cumsum([]).tolist() == []
assert t.cumsum().dtype == np.int64
assert str(np.cumsum(np.array([-0.0]))[0]) == '-0.0'
assert np.cumsum([0.1] * 10).tolist() == [
    0.1,
    0.2,
    0.30000000000000004,
    0.4,
    0.5,
    0.6,
    0.7,
    0.7999999999999999,
    0.8999999999999999,
    0.9999999999999999,
]

# === median ===
assert np.median(t) == 1.5
assert np.median([3, 1, 2]) == 2.0
assert np.median([1.5, 2.5, 4.0, 0.5]) == 2.0
assert np.median(tm) == 5.5
assert np.median(tm.T) == 5.5
assert str(np.median(tf)) == 'nan'
assert np.median(7) == 7.0
assert np.median([True, False, True]) == 1.0
assert np.median(tm, axis=None) == 5.5

# === sum and mean of views follow NumPy's order ===
w = np.array([1e0, 1e3, 1e-3, 1e6, 1e-6, 1e9, 1e-9])
n = np.arange(12000)
big = (((n * 7919) % 1013 - 506) / 7.0 * w[n % 7]).reshape(300, 40)
long = big.reshape(3, 4000)
assert big.sum() == -151427541226.14096
assert big.T.sum() == -151427541226.14096
assert big[::-1].sum() == -151427541226.14044
assert big[5:, 3:].sum() == -180577710671.2755
assert big[:, ::3].sum() == -176552872123.61926
assert big[::3].sum() == 59823695338.18808
assert big.T[::2].sum() == -189613179687.8874
assert big.reshape(3, 100, 40)[:, 1:, 1:].sum() == -43558400063.36171
assert big.mean() == -12618961.76884508
assert big.T.mean() == -12618961.76884508
assert big[5:, 3:].mean() == -16543995.480648238
assert big.reshape(30, 400)[:, ::-1].sum() == -151427541226.14044
assert np.vstack([long, long, long])[:, ::-1].sum() == -454282623678.42175
assert np.hstack([long, long, long])[:, ::-1].sum() == -454282623678.422
assert (big[:, :1].sum(axis=0)).tolist() == [-103976135799.6136]
assert big[:1].sum(axis=1).tolist() == [22076391546.37593]
assert big.astype(int).T.mean() == -12618961.768833334
assert big.astype(int)[5:, 3:].mean() == -16543995.48053138
assert big.astype(int)[::-1].mean() == -12618961.768833334
assert big.T.std() == 15789177915.019732
assert big[5:, 3:].var() == 2.493667706259422e20
assert (big.T.var(axis=0)[:2]).tolist() == [2.8900943168745305e20, 1.8363839479562528e20]
assert (big.T.std(axis=1)[:2]).tolist() == [15691099760.130459, 16064900340.064657]

# === a nan ddof gives nan ===
assert str(np.array([1.0, 2.0]).var(ddof=float('nan'))) == 'nan'
assert str(np.array([1.0, 2.0]).std(ddof=np.nan)) == 'nan'
assert repr(np.array([[1.0, 2.0], [3.0, 4.0]]).var(axis=0, ddof=np.nan)) == 'array([nan, nan])'
assert np.zeros((0, 5)).sum() == 0.0

# === median of odd, even and special values ===
assert np.median(np.array([5.0, 1.0, 3.0])) == 3.0
assert np.median(np.array([4.0, 1.0, 3.0, 2.0])) == 2.5
assert np.median(np.array([3.0])) == 3.0
assert np.median(np.array([1.0, float('inf'), -float('inf'), 2.0])) == 1.5
assert str(np.median(np.array([1e308, 1e308]))) == 'inf'
assert np.median(np.arange(12).reshape(3, 4)[:, ::2]) == 5.0

# === any and all past the first block ===
flags = np.zeros(10000, dtype=bool)
assert flags.any() == False
flags[9999] = True
assert flags.any() == True
assert flags[::3].any() == True
assert flags[:9999].any() == False
assert (~flags).all() == False
assert (~flags)[:9999].all() == True

# === argmax and argmin keep the first of equal values and the first nan ===
assert np.argmax(np.array([1.0, 3.0, 3.0])) == 1
assert np.argmin(np.array([1.0, 3.0, 1.0])) == 0
assert np.argmax(np.array([1.0, np.nan, 5.0, np.nan])) == 1
assert np.argmin(np.array([1.0, np.nan, 0.0])) == 1
assert np.argmax(np.array([2, 9, 9, 1])) == 1
assert np.argmax(np.array([False, True, True])) == 1

# === array_equal across dtypes ===
assert np.array_equal(np.arange(3), np.array([0.0, 1.0, 2.0])) == True
assert np.array_equal(np.array([True, False]), np.array([1, 0])) == True
assert np.array_equal(np.array([np.nan]), np.array([np.nan])) == False
assert np.array_equal(np.array([0.0]), np.array([-0.0])) == True
assert np.array_equal(np.arange(4), np.arange(2)) == False
assert np.array_equal(np.arange(6).reshape(2, 3).T, np.arange(6).reshape(2, 3).T.copy()) == True

# === cumsum and cumprod along an axis ===
table = np.arange(1, 13).reshape(3, 4)
assert np.cumsum(table, axis=0).tolist() == [[1, 2, 3, 4], [6, 8, 10, 12], [15, 18, 21, 24]]
assert table.cumsum(axis=1).tolist() == [[1, 3, 6, 10], [5, 11, 18, 26], [9, 19, 30, 42]]
assert table.cumsum(-1).tolist() == table.cumsum(axis=1).tolist()
assert table.T.cumsum(axis=0).tolist() == table.cumsum(axis=1).T.tolist()
assert np.arange(24).reshape(2, 3, 4).cumsum(axis=1)[1].tolist() == [
    [12, 13, 14, 15],
    [28, 30, 32, 34],
    [48, 51, 54, 57],
]
assert (table * 0.1).cumsum(axis=0)[2].tolist() == [1.5, 1.8, 2.1, 2.4000000000000004]
assert (table > 3).cumsum(axis=1).tolist() == [[0, 0, 0, 1], [1, 2, 3, 4], [1, 2, 3, 4]]
assert np.zeros((0, 3)).cumsum(axis=0).shape == (0, 3)
assert np.zeros((3, 0)).cumsum(axis=0).shape == (3, 0)
assert str(np.array([-0.0, -0.0]).cumsum()) == '[-0. -0.]'
assert np.cumprod(np.array([1, 2, 3, 4])).tolist() == [1, 2, 6, 24]
assert np.array([1.5, 2.0, 0.5]).cumprod().tolist() == [1.5, 3.0, 1.5]
assert table.cumprod(axis=1).tolist() == [[1, 2, 6, 24], [5, 30, 210, 1680], [9, 90, 990, 11880]]
assert np.cumprod(table, axis=0).tolist() == [[1, 2, 3, 4], [5, 12, 21, 32], [45, 120, 231, 384]]
assert np.array([True, True, False]).cumprod().tolist() == [1, 1, 0]
assert np.cumprod([1, 2, 3]).tolist() == [1, 2, 6]
assert np.cumprod(5).tolist() == [5]

# === keepdims ===
kg = np.arange(12).reshape(3, 4)
assert kg.sum(axis=1, keepdims=True).tolist() == [[6], [22], [38]]
assert np.sum(kg, axis=0, keepdims=True).tolist() == [[12, 15, 18, 21]]
assert kg.sum(keepdims=True).tolist() == [[66]]
assert kg.sum(keepdims=True).shape == (1, 1)
assert kg.sum(axis=1, keepdims=False).tolist() == [6, 22, 38]
assert kg.mean(axis=1, keepdims=True).tolist() == [[1.5], [5.5], [9.5]]
assert np.mean(kg, keepdims=True).tolist() == [[5.5]]
assert kg.max(axis=0, keepdims=True).tolist() == [[8, 9, 10, 11]]
assert np.min(kg, axis=1, keepdims=True).tolist() == [[0], [4], [8]]
assert np.amax(kg, axis=1, keepdims=True).tolist() == [[3], [7], [11]]
assert kg.prod(axis=1, keepdims=True).tolist() == [[0], [840], [7920]]
assert (kg > 4).any(axis=1, keepdims=True).tolist() == [[False], [True], [True]]
assert np.all(kg > 4, axis=0, keepdims=True).tolist() == [[False, False, False, False]]
assert kg.argmax(axis=1, keepdims=True).tolist() == [[3], [3], [3]]
assert np.argmin(kg, keepdims=True).tolist() == [[0]]
kv = np.array([[1.0, 3.0], [5.0, 7.0]])
assert kv.var(axis=0, keepdims=True).tolist() == [[4.0, 4.0]]
assert np.std(kv, axis=1, keepdims=True).tolist() == [[1.0], [1.0]]
assert np.var(kv, axis=0, ddof=1, keepdims=True).tolist() == [[8.0, 8.0]]
assert (kg - kg.mean(axis=0, keepdims=True)).tolist() == [[-4.0] * 4, [0.0] * 4, [4.0] * 4]
assert (kg / kg.sum(axis=1, keepdims=True)).shape == (3, 4)
assert kg.T.sum(axis=0, keepdims=True).tolist() == [[6, 22, 38]]
assert np.array(5).sum(keepdims=True).shape == ()
assert np.zeros((0, 3)).sum(axis=0, keepdims=True).tolist() == [[0.0, 0.0, 0.0]]
assert np.amin(kg) == 0
assert np.amax(kg) == 11
assert np.amin(kg, axis=0).tolist() == [0, 1, 2, 3]

# === reductions over several axes ===
kc = np.arange(24).reshape(2, 3, 4)
assert kc.sum(axis=(0, 1)).tolist() == [60, 66, 72, 78]
assert kc.sum(axis=(1, 2)).tolist() == [66, 210]
assert kc.sum(axis=(0, 2)).tolist() == [60, 92, 124]
assert kc.sum(axis=(-1, 0)).tolist() == [60, 92, 124]
assert kc.sum(axis=(0, 1, 2)) == 276
assert kc.sum(axis=(1,)).tolist() == [[12, 15, 18, 21], [48, 51, 54, 57]]
assert np.sum(kc, axis=(2, 0), keepdims=True).tolist() == [[[60], [92], [124]]]
assert kc.max(axis=(0, 2)).tolist() == [15, 19, 23]
assert np.min(kc, axis=(1, 2)).tolist() == [0, 12]
assert kc.mean(axis=(0, 1)).tolist() == [10.0, 11.0, 12.0, 13.0]
assert kc.mean(axis=(1, 2), keepdims=True).tolist() == [[[5.5]], [[17.5]]]
assert (kc > 20).any(axis=(1, 2)).tolist() == [False, True]
assert (kc > 20).all(axis=(0, 1)).tolist() == [False, False, False, False]
assert kc.prod(axis=(0, 1)).tolist() == [
    0,
    1 * 5 * 9 * 13 * 17 * 21,
    2 * 6 * 10 * 14 * 18 * 22,
    3 * 7 * 11 * 15 * 19 * 23,
]
assert kc.T.sum(axis=(0, 1)).tolist() == [66, 210]
assert kc[:, ::-1, ::2].sum(axis=(0, 2)).tolist() == [60, 44, 28]
assert np.var(np.array([[1.0, 3.0], [5.0, 7.0]]), axis=(0, 1)) == 5.0
assert np.zeros((2, 0, 3)).sum(axis=(0, 1)).tolist() == [0.0, 0.0, 0.0]
try:
    kc.sum(axis=(0, 0))
    assert False, 'expected a repeated axis to fail'
except ValueError as exc:
    assert str(exc) == "duplicate value in 'axis'"
try:
    kc.sum(axis=(0, 3))
    assert False, 'expected an axis out of bounds to fail'
except ValueError as exc:
    assert str(exc) == 'axis 3 is out of bounds for array of dimension 3'
