import numpy as np

# === concatenate ===
p = np.array([3, -1, 0, 7])
q = np.array([0.5, 1.5])
pm = np.arange(12).reshape(3, 4)
assert np.concatenate([p, p]).tolist() == [3, -1, 0, 7, 3, -1, 0, 7]
assert np.concatenate((p, q)).tolist() == [3.0, -1.0, 0.0, 7.0, 0.5, 1.5]
assert np.concatenate((p, q)).dtype == np.float64
assert np.concatenate([p > 0, p]).tolist() == [1, 0, 0, 1, 3, -1, 0, 7]
assert np.concatenate([p]).tolist() == [3, -1, 0, 7]
assert np.concatenate([[1, 2], [3]]).tolist() == [1, 2, 3]
assert np.concatenate([p, [9.5]]).tolist() == [3.0, -1.0, 0.0, 7.0, 9.5]
assert np.concatenate([pm, pm]).tolist() == [
    [0, 1, 2, 3],
    [4, 5, 6, 7],
    [8, 9, 10, 11],
    [0, 1, 2, 3],
    [4, 5, 6, 7],
    [8, 9, 10, 11],
]
assert np.concatenate([pm, pm * 0.5], axis=1).tolist() == [
    [0.0, 1.0, 2.0, 3.0, 0.0, 0.5, 1.0, 1.5],
    [4.0, 5.0, 6.0, 7.0, 2.0, 2.5, 3.0, 3.5],
    [8.0, 9.0, 10.0, 11.0, 4.0, 4.5, 5.0, 5.5],
]
assert np.concatenate([pm, pm], axis=-1).shape == (3, 8)
assert np.concatenate([pm, pm], -2).shape == (6, 4)
assert np.concatenate([pm.T, pm.T]).shape == (8, 3)
assert np.concatenate([pm, p], axis=None).tolist() == [0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 3, -1, 0, 7]
assert np.concatenate([pm[:, ::-1], pm[::-1]]).tolist() == [
    [3, 2, 1, 0],
    [7, 6, 5, 4],
    [11, 10, 9, 8],
    [8, 9, 10, 11],
    [4, 5, 6, 7],
    [0, 1, 2, 3],
]
assert np.concatenate([pm[:0], pm]).tolist() == [[0, 1, 2, 3], [4, 5, 6, 7], [8, 9, 10, 11]]
assert np.concatenate([np.zeros((2, 0)), np.zeros((2, 3))], axis=1).shape == (2, 3)
assert np.concatenate([p, p, p, p]).shape == (16,)
try:
    np.concatenate([])
    assert False, 'expected no arrays to fail'
except ValueError as exc:
    assert str(exc) == 'need at least one array to concatenate'
try:
    np.concatenate([p, 5])
    assert False, 'expected a 0-d array to fail'
except ValueError as exc:
    assert (
        str(exc)
        == 'all the input arrays must have same number of dimensions, but the array at index 0 has 1 dimension(s) and the array at index 1 has 0 dimension(s)'
    )
try:
    np.concatenate([pm, p])
    assert False, 'expected a dimension mismatch'
except ValueError as exc:
    assert (
        str(exc)
        == 'all the input arrays must have same number of dimensions, but the array at index 0 has 2 dimension(s) and the array at index 1 has 1 dimension(s)'
    )
try:
    np.concatenate([pm, pm[:, :2]])
    assert False, 'expected a shape mismatch'
except ValueError as exc:
    assert (
        str(exc)
        == 'all the input array dimensions except for the concatenation axis must match exactly, but along dimension 1, the array at index 0 has size 4 and the array at index 1 has size 2'
    )
try:
    np.concatenate([pm, pm], axis=2)
    assert False, 'expected an axis error'
except ValueError as exc:
    assert str(exc) == 'axis 2 is out of bounds for array of dimension 2'

# === vstack, hstack and append ===
assert np.vstack([p, p]).tolist() == [[3, -1, 0, 7], [3, -1, 0, 7]]
assert np.vstack((pm, [0, 0, 0, 0])).tolist() == [[0, 1, 2, 3], [4, 5, 6, 7], [8, 9, 10, 11], [0, 0, 0, 0]]
assert np.vstack([p, p * 0.5]).tolist() == [[3.0, -1.0, 0.0, 7.0], [1.5, -0.5, 0.0, 3.5]]
assert np.vstack([1, 2, 3]).tolist() == [[1], [2], [3]]
assert np.vstack([pm, pm]).shape == (6, 4)
assert np.hstack([p, q]).tolist() == [3.0, -1.0, 0.0, 7.0, 0.5, 1.5]
assert np.hstack([pm, pm]).tolist() == [
    [0, 1, 2, 3, 0, 1, 2, 3],
    [4, 5, 6, 7, 4, 5, 6, 7],
    [8, 9, 10, 11, 8, 9, 10, 11],
]
assert np.hstack([1, 2, 3]).tolist() == [1, 2, 3]
assert np.hstack([pm, [[1], [2], [3]]]).tolist() == [[0, 1, 2, 3, 1], [4, 5, 6, 7, 2], [8, 9, 10, 11, 3]]
assert np.hstack([p]).shape == (4,)
assert np.append(p, 9).tolist() == [3, -1, 0, 7, 9]
assert np.append(p, [1.5, 2.5]).tolist() == [3.0, -1.0, 0.0, 7.0, 1.5, 2.5]
assert np.append(pm, [1, 2]).tolist() == [0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 1, 2]
assert np.append(pm, [[9, 9, 9, 9]], axis=0).tolist() == [[0, 1, 2, 3], [4, 5, 6, 7], [8, 9, 10, 11], [9, 9, 9, 9]]
assert np.append(pm, [[1], [2], [3]], axis=1).tolist() == [[0, 1, 2, 3, 1], [4, 5, 6, 7, 2], [8, 9, 10, 11, 3]]
assert np.append([], [1, 2]).tolist() == [1.0, 2.0]
assert np.append(p, p).shape == (8,)
try:
    np.vstack([p, q])
    assert False, 'expected a shape mismatch'
except ValueError as exc:
    assert (
        str(exc)
        == 'all the input array dimensions except for the concatenation axis must match exactly, but along dimension 1, the array at index 0 has size 4 and the array at index 1 has size 2'
    )
try:
    np.append(pm, [9, 9, 9, 9], axis=0)
    assert False, 'expected a dimension mismatch'
except ValueError as exc:
    assert (
        str(exc)
        == 'all the input arrays must have same number of dimensions, but the array at index 0 has 2 dimension(s) and the array at index 1 has 1 dimension(s)'
    )

# === reshape, ravel, flatten, transpose and squeeze ===
assert np.reshape(p, (2, 2)).tolist() == [[3, -1], [0, 7]]
assert np.reshape([1, 2, 3, 4], (2, -1)).tolist() == [[1, 2], [3, 4]]
assert np.ravel(pm).tolist() == [0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11]
assert pm.ravel().tolist() == [0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11]
assert pm.T.ravel().tolist() == [0, 4, 8, 1, 5, 9, 2, 6, 10, 3, 7, 11]
assert np.ravel([[1, 2], [3, 4]]).tolist() == [1, 2, 3, 4]
assert pm.flatten().tolist() == [0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11]
assert pm.T.flatten().tolist() == [0, 4, 8, 1, 5, 9, 2, 6, 10, 3, 7, 11]
assert (pm[:, ::2].ravel()).tolist() == [0, 2, 4, 6, 8, 10]
assert np.ravel(5).tolist() == [5]
r = pm.ravel()
r[0] = 99
# ravel shares the elements when they are in order; flatten copies
assert pm[0, 0] == 99
fl = pm.flatten()
fl[0] = 0
assert pm[0, 0] == 99
tr = pm.T.ravel()
tr[0] = -5
assert pm[0, 0] == 99
pm[0, 0] = 0
assert np.transpose(pm).tolist() == [[0, 4, 8], [1, 5, 9], [2, 6, 10], [3, 7, 11]]
assert pm.transpose().tolist() == [[0, 4, 8], [1, 5, 9], [2, 6, 10], [3, 7, 11]]
assert pm.transpose().shape == (4, 3)
assert pm.reshape(2, 3, 2).transpose(1, 0, 2).shape == (3, 2, 2)
assert pm.reshape(2, 3, 2).transpose(1, 0, 2).tolist() == [[[0, 1], [6, 7]], [[2, 3], [8, 9]], [[4, 5], [10, 11]]]
assert pm.reshape(2, 3, 2).transpose((2, 0, 1)).tolist() == [[[0, 2, 4], [6, 8, 10]], [[1, 3, 5], [7, 9, 11]]]
assert np.transpose(pm.reshape(2, 3, 2), (0, 2, 1)).tolist() == [[[0, 2, 4], [1, 3, 5]], [[6, 8, 10], [7, 9, 11]]]
assert pm.reshape(2, 3, 2).transpose(-1, 0, 1).shape == (2, 2, 3)
assert pm.transpose(None).shape == (4, 3)
assert p.transpose().tolist() == [3, -1, 0, 7]
assert np.transpose([[1, 2], [3, 4]]).tolist() == [[1, 3], [2, 4]]
tv = pm.transpose(1, 0)
tv[0, 1] = 40
# a transpose is a view
assert pm[1, 0] == 40
pm[1, 0] = 4
assert np.squeeze(pm.reshape(1, 3, 1, 4)).tolist() == [[0, 1, 2, 3], [4, 5, 6, 7], [8, 9, 10, 11]]
assert pm[:1].squeeze().tolist() == [0, 1, 2, 3]
assert pm.reshape(1, 12, 1).squeeze().shape == (12,)
assert np.squeeze(pm).shape == (3, 4)
assert np.squeeze(np.ones((1, 1))) == 1.0
assert np.squeeze([[5]]) == 5
sq = pm[:1].squeeze()
sq[0] = 77
assert pm[0, 0] == 77
pm[0, 0] = 0
try:
    pm.transpose(0, 0)
    assert False, 'expected a repeated axis to fail'
except ValueError as exc:
    assert str(exc) == 'repeated axis in transpose'
try:
    pm.transpose(0)
    assert False, 'expected too few axes to fail'
except ValueError as exc:
    assert str(exc) == "axes don't match array"
try:
    pm.transpose(0, 2)
    assert False, 'expected an axis error'
except ValueError as exc:
    assert str(exc) == 'axis 2 is out of bounds for array of dimension 2'

# === copy, shape, size, ndim, atleast_1d and atleast_2d ===
assert np.copy(p).tolist() == [3, -1, 0, 7]
assert np.copy([1, 2]).tolist() == [1, 2]
assert np.shape(pm) == (3, 4)
assert np.shape([[1, 2], [3, 4]]) == (2, 2)
assert np.shape(5) == ()
assert np.shape([]) == (0,)
assert np.size(pm) == 12
assert np.size([1, 2, 3]) == 3
assert np.size(7) == 1
assert np.ndim(pm) == 2
assert np.ndim(5) == 0
assert np.ndim([[1]]) == 2
cp = np.copy(p)
cp[0] = 100
assert p[0] == 3
assert np.atleast_1d(5).tolist() == [5]
assert (np.atleast_1d(p) is p) == True
assert np.atleast_1d([1, 2]).tolist() == [1, 2]
assert np.atleast_2d(p).tolist() == [[3, -1, 0, 7]]
assert np.atleast_2d(p).shape == (1, 4)
assert np.atleast_2d(3.5).tolist() == [[3.5]]
assert (np.atleast_2d(pm) is pm) == True
assert np.atleast_2d([1, 2]).shape == (1, 2)
assert np.atleast_1d(pm).shape == (3, 4)
al = np.atleast_2d(p)
al[0, 0] = -3
# atleast_2d of an array is a view
assert p[0] == -3
p[0] = 3

# === sort, argsort and unique ===
u = np.array([3.5, -1.0, float('nan'), 0.0, float('inf'), -2.25])
rows = np.array([[3, 1, 2], [9, 7, 8]])
assert np.sort(p).tolist() == [-1, 0, 3, 7]
assert repr(np.sort(u)) == 'array([-2.25, -1.  ,  0.  ,  3.5 ,   inf,   nan])'
assert np.sort(rows).tolist() == [[1, 2, 3], [7, 8, 9]]
assert np.sort(rows.T).tolist() == [[3, 9], [1, 7], [2, 8]]
assert np.sort([True, False, True]).tolist() == [False, True, True]
assert np.sort([3, 1, 2]).tolist() == [1, 2, 3]
assert np.sort(p).dtype == np.int64
assert np.sort(p[::-1]).tolist() == [-1, 0, 3, 7]
assert np.sort([]).tolist() == []
assert np.sort([[2.5, 0.5], [1.5, -1.5]]).tolist() == [[0.5, 2.5], [-1.5, 1.5]]
assert p.tolist() == [3, -1, 0, 7]
s1 = p.copy()
s1.sort()
assert s1.tolist() == [-1, 0, 3, 7]
s2 = rows[:, ::-1].copy()
s2[1].sort()
assert s2.tolist() == [[2, 1, 3], [7, 8, 9]]
s3 = rows[::-1].copy()
s3.T[0].sort()
assert s3.tolist() == [[3, 7, 8], [9, 1, 2]]
s4 = u.copy()
s4.sort()
assert repr(s4) == 'array([-2.25, -1.  ,  0.  ,  3.5 ,   inf,   nan])'
assert (p.copy().sort() is None) == True
assert np.argsort(p).tolist() == [1, 2, 0, 3]
assert p.argsort().tolist() == [1, 2, 0, 3]
assert u.argsort().tolist() == [5, 1, 3, 0, 4, 2]
assert np.argsort(rows).tolist() == [[1, 2, 0], [1, 2, 0]]
assert np.argsort([3, 1, 2]).tolist() == [1, 2, 0]
assert np.argsort([2, 1, 2, 1, 0]).tolist() == [4, 1, 3, 0, 2]
assert np.argsort(p).dtype == np.int64
assert np.argsort([]).tolist() == []
assert (p[np.argsort(p)]).tolist() == [-1, 0, 3, 7]
assert np.argsort(-p).tolist() == [3, 0, 2, 1]
assert np.unique(p).tolist() == [-1, 0, 3, 7]
assert np.unique([3, 1, 3, 1, 2]).tolist() == [1, 2, 3]
assert repr(np.unique(np.array([1.5, float('nan'), 1.5, float('nan'), -2.0]))) == 'array([-2. ,  1.5,  nan])'
assert np.unique(np.arange(12).reshape(3, 4) % 3).tolist() == [0, 1, 2]
assert np.unique([True, False, True]).tolist() == [False, True]
assert np.unique([]).tolist() == []
assert np.unique([0.0, -0.0]).shape == (1,)
assert np.unique(p).dtype == np.int64
assert np.unique(5).tolist() == [5]

# === nonzero and flatnonzero ===
assert [axis.tolist() for axis in np.nonzero(p)] == [[0, 1, 3]]
assert [axis.tolist() for axis in p.nonzero()] == [[0, 1, 3]]
assert [axis.tolist() for axis in (rows > 7).nonzero()] == [[1, 1], [0, 2]]
assert [axis.tolist() for axis in np.nonzero([0.0, 1.5, 0.0])] == [[1]]
assert [axis.tolist() for axis in np.nonzero(rows > 100)] == [[], []]
assert [axis.tolist() for axis in np.nonzero([True, False, True])] == [[0, 2]]
assert len(np.nonzero(np.zeros((2, 3, 4)))) == 3
assert np.flatnonzero(rows > 7).tolist() == [3, 5]
assert np.flatnonzero(p).tolist() == [0, 1, 3]
assert np.flatnonzero([0, 0]).tolist() == []
assert np.flatnonzero(rows.T % 2).tolist() == [0, 1, 2, 3]
assert np.flatnonzero(p).dtype == np.int64
try:
    np.nonzero(5)
    assert False, 'expected nonzero of a scalar to fail'
except ValueError as exc:
    assert str(exc) == 'Calling nonzero on 0d arrays is not allowed. Use np.atleast_1d(scalar).nonzero() instead.'

# === item and fill ===
assert np.array([7]).item() == 7
assert np.array([[2.5]]).item() == 2.5
assert np.array([True]).item() == True
assert p[1:2].item() == -1
assert (type(np.array([7]).item()) is int) == True
z = np.zeros(3)
z.fill(4)
assert z.tolist() == [4.0, 4.0, 4.0]
zi = np.zeros((2, 2), dtype=int)
zi[0].fill(7.9)
assert zi.tolist() == [[7, 7], [0, 0]]
zi.T[0].fill(True)
assert zi.tolist() == [[1, 7], [1, 0]]
assert (z.fill(1) is None) == True
try:
    p.item()
    assert False, 'expected item of several elements to fail'
except ValueError as exc:
    assert str(exc) == 'can only convert an array of size 1 to a Python scalar'
try:
    np.array([]).item()
    assert False, 'expected item of no elements to fail'
except ValueError as exc:
    assert str(exc) == 'can only convert an array of size 1 to a Python scalar'
try:
    z.fill([1, 2])
    assert False, 'expected filling with a list to fail'
except ValueError as exc:
    assert str(exc) == 'setting an array element with a sequence.'

# === squeezing every axis leaves a 0-d array ===
zero_d = np.squeeze(np.array([[7]]))
assert zero_d.shape == ()
assert zero_d.item() == 7
assert repr(zero_d) == 'array(7)'

# === empty arrays ===
assert np.sort(np.zeros((0, 5))).shape == (0, 5)
assert np.argsort(np.zeros((0, 5))).shape == (0, 5)
assert np.zeros((3, 0)).tolist() == [[], [], []]
assert np.concatenate([np.zeros((0, 2)), np.zeros((0, 2))]).shape == (0, 2)
try:
    pm.transpose([0] * 50)
    assert False, 'expected too many axes to fail'
except ValueError as exc:
    assert str(exc) == "axes don't match array"

# === append flattens arrays with more than one axis ===
assert np.append(pm, pm.T).tolist() == pm.ravel().tolist() + pm.T.ravel().tolist()
assert np.append(np.arange(3), 7).tolist() == [0, 1, 2, 7]
assert np.concatenate([pm, np.arange(2)], axis=None).tolist() == pm.ravel().tolist() + [0, 1]
