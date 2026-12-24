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

# === stack, column_stack and dstack ===
sa = np.arange(6)
sg = np.arange(12).reshape(3, 4)
sf = np.array([1.5, -2.0, 3.0])
assert np.stack([sa, sa * 2]).tolist() == [[0, 1, 2, 3, 4, 5], [0, 2, 4, 6, 8, 10]]
assert np.stack([sa, sa * 2], axis=1).tolist() == [[0, 0], [1, 2], [2, 4], [3, 6], [4, 8], [5, 10]]
assert np.stack([sg, sg], axis=-1).shape == (3, 4, 2)
assert np.stack((sa, sa * 0.5)).dtype == np.float64
try:
    np.stack([sa, sg])
    assert False, 'expected mismatched shapes to fail'
except ValueError as exc:
    assert str(exc) == 'all input arrays must have the same shape'
try:
    np.stack([])
    assert False, 'expected no arrays to fail'
except ValueError as exc:
    assert str(exc) == 'need at least one array to stack'
assert np.column_stack([sa, sa * 2]).tolist() == [[0, 0], [1, 2], [2, 4], [3, 6], [4, 8], [5, 10]]
assert np.column_stack([sg, np.arange(3)]).tolist() == [[0, 1, 2, 3, 0], [4, 5, 6, 7, 1], [8, 9, 10, 11, 2]]
assert np.dstack([sa, sa]).shape == (1, 6, 2)
assert np.dstack([sg, sg]).shape == (3, 4, 2)
assert np.dstack([sg, sg])[1, 2].tolist() == [6, 6]

# === expand_dims, swapaxes and flip are views ===
assert np.expand_dims(sa, 0).shape == (1, 6)
assert np.expand_dims(sg, 1).shape == (3, 1, 4)
assert np.expand_dims(sg, -1).shape == (3, 4, 1)
assert np.expand_dims(sg, axis=2).shape == (3, 4, 1)
assert np.swapaxes(sg, 0, 1).tolist() == [[0, 4, 8], [1, 5, 9], [2, 6, 10], [3, 7, 11]]
assert sg.swapaxes(1, 0).shape == (4, 3)
assert np.squeeze(np.expand_dims(sg, 1), axis=1).shape == (3, 4)
assert np.expand_dims(sg, 0).squeeze(0).shape == (3, 4)
try:
    np.squeeze(sg, axis=0)
    assert False, 'expected a long axis to fail'
except ValueError as exc:
    assert str(exc) == 'cannot select an axis to squeeze out which has size not equal to one'
assert np.flip(sg).tolist() == [[11, 10, 9, 8], [7, 6, 5, 4], [3, 2, 1, 0]]
assert np.flip(sg, 0).tolist() == [[8, 9, 10, 11], [4, 5, 6, 7], [0, 1, 2, 3]]
assert np.flip(sg, axis=1).tolist() == [[3, 2, 1, 0], [7, 6, 5, 4], [11, 10, 9, 8]]
assert np.flipud(sg).tolist() == [[8, 9, 10, 11], [4, 5, 6, 7], [0, 1, 2, 3]]
assert np.fliplr(sg).tolist() == [[3, 2, 1, 0], [7, 6, 5, 4], [11, 10, 9, 8]]
try:
    np.fliplr(sa)
    assert False, 'expected a 1-D array to fail'
except ValueError as exc:
    assert str(exc) == 'Input must be >= 2-d.'
sv = sg.copy()
np.flip(sv, 0)[0, 0] = -1
np.expand_dims(sv, 0)[0, 0, 1] = -2
sv.swapaxes(0, 1)[2, 0] = -3
assert sv.tolist() == [[0, -2, -3, 3], [4, 5, 6, 7], [-1, 9, 10, 11]]

# === repeat, tile and roll ===
assert np.repeat(sa[:3], 2).tolist() == [0, 0, 1, 1, 2, 2]
assert np.repeat(sg, 2, axis=0).tolist() == [
    [0, 1, 2, 3],
    [0, 1, 2, 3],
    [4, 5, 6, 7],
    [4, 5, 6, 7],
    [8, 9, 10, 11],
    [8, 9, 10, 11],
]
assert sg.repeat(2, axis=1).tolist() == [
    [0, 0, 1, 1, 2, 2, 3, 3],
    [4, 4, 5, 5, 6, 6, 7, 7],
    [8, 8, 9, 9, 10, 10, 11, 11],
]
assert np.repeat(sa, 0).tolist() == []
assert np.repeat(3.5, 3).tolist() == [3.5, 3.5, 3.5]
assert np.repeat(sg, 2).shape == (24,)
assert np.tile(sa[:3], 2).tolist() == [0, 1, 2, 0, 1, 2]
assert np.tile(sa[:2], (2, 2)).tolist() == [[0, 1, 0, 1], [0, 1, 0, 1]]
assert np.tile(sg[:2, :2], (1, 2)).tolist() == [[0, 1, 0, 1], [4, 5, 4, 5]]
assert np.tile(sg[:1, :2], 2).tolist() == [[0, 1, 0, 1]]
assert np.tile(sf, 0).tolist() == []
assert np.roll(sa, 2).tolist() == [4, 5, 0, 1, 2, 3]
assert np.roll(sa, -1).tolist() == [1, 2, 3, 4, 5, 0]
assert np.roll(sa, 13).tolist() == [5, 0, 1, 2, 3, 4]
assert np.roll(sg, 1).tolist() == [[11, 0, 1, 2], [3, 4, 5, 6], [7, 8, 9, 10]]
assert np.roll(sg, 1, axis=0).tolist() == [[8, 9, 10, 11], [0, 1, 2, 3], [4, 5, 6, 7]]
assert np.roll(sg, -1, axis=1).tolist() == [[1, 2, 3, 0], [5, 6, 7, 4], [9, 10, 11, 8]]
assert np.roll(sf, 0).tolist() == [1.5, -2.0, 3.0]

# === pad ===
assert np.pad(sa[:3], 1).tolist() == [0, 0, 1, 2, 0]
assert np.pad(sa[:3], (1, 2)).tolist() == [0, 0, 1, 2, 0, 0]
assert np.pad(sa[:3], (1, 2), constant_values=9).tolist() == [9, 0, 1, 2, 9, 9]
assert np.pad(sa[:3], 2, mode='edge').tolist() == [0, 0, 0, 1, 2, 2, 2]
assert np.pad(sg[:2, :2], 1).tolist() == [[0, 0, 0, 0], [0, 0, 1, 0], [0, 4, 5, 0], [0, 0, 0, 0]]
assert np.pad(sg[:2, :2], ((1, 0), (0, 2))).tolist() == [[0, 0, 0, 0], [0, 1, 0, 0], [4, 5, 0, 0]]
assert np.pad(sg[:2, :2], ((1, 2),)).tolist() == [
    [0, 0, 0, 0, 0],
    [0, 0, 1, 0, 0],
    [0, 4, 5, 0, 0],
    [0, 0, 0, 0, 0],
    [0, 0, 0, 0, 0],
]
assert np.pad(sf, 1, 'constant', constant_values=0.5).tolist() == [0.5, 1.5, -2.0, 3.0, 0.5]
assert np.pad(sg[:2, :2], ((0, 1), (2, 0)), mode='edge').tolist() == [[0, 0, 0, 1], [4, 4, 4, 5], [4, 4, 4, 5]]

# === delete, insert and take ===
assert np.delete(sa, 1).tolist() == [0, 2, 3, 4, 5]
assert np.delete(sa, [0, -1]).tolist() == [1, 2, 3, 4]
assert np.delete(sg, 1, axis=0).tolist() == [[0, 1, 2, 3], [8, 9, 10, 11]]
assert np.delete(sg, [0, 2], axis=1).tolist() == [[1, 3], [5, 7], [9, 11]]
assert np.delete(sg, 0).tolist() == [1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11]
try:
    np.delete(sa, 9)
    assert False, 'expected an index out of bounds to fail'
except IndexError as exc:
    assert str(exc) == 'index 9 is out of bounds for axis 0 with size 6'
assert np.insert(sa, 1, 99).tolist() == [0, 99, 1, 2, 3, 4, 5]
assert np.insert(sa, 6, [7, 8]).tolist() == [0, 1, 2, 3, 4, 5, 7, 8]
assert np.insert(sa, -1, 5.7).tolist() == [0, 1, 2, 3, 4, 5, 5]
assert np.insert(sf, 0, 1).tolist() == [1.0, 1.5, -2.0, 3.0]
assert np.insert(sg, 2, 0).shape == (13,)
try:
    np.insert(sa, 9, 1)
    assert False, 'expected an index out of bounds to fail'
except IndexError as exc:
    assert str(exc) == 'index 9 is out of bounds for axis 0 with size 6'
assert np.take(sa, [0, -1, 2]).tolist() == [0, 5, 2]
assert np.take(sg, [0, 2], axis=1).tolist() == [[0, 2], [4, 6], [8, 10]]
assert np.take(sg, 1, axis=0).tolist() == [4, 5, 6, 7]
assert np.take(sg, 5) == 5
assert sg.take([1, 0], axis=0).tolist() == [[4, 5, 6, 7], [0, 1, 2, 3]]
assert sg.take([11, 0]).tolist() == [11, 0]
try:
    np.take(sa, 7)
    assert False, 'expected an index out of bounds to fail'
except IndexError as exc:
    assert str(exc) == 'index 7 is out of bounds for axis 0 with size 6'

# === diag, triu, tril, trace and fill_diagonal ===
assert np.diag([1, 2, 3]).tolist() == [[1, 0, 0], [0, 2, 0], [0, 0, 3]]
assert np.diag([1.5, 2.5], k=1).tolist() == [[0.0, 1.5, 0.0], [0.0, 0.0, 2.5], [0.0, 0.0, 0.0]]
assert np.diag([1, 2], -1).tolist() == [[0, 0, 0], [1, 0, 0], [0, 2, 0]]
assert np.diag(sg).tolist() == [0, 5, 10]
assert np.diag(sg, 1).tolist() == [1, 6, 11]
assert np.diag(sg, -2).tolist() == [8]
assert np.diag(sg, 9).tolist() == []
assert np.diag(sg.T, 1).tolist() == [4, 9]
try:
    np.diag(np.zeros((2, 2, 2)))
    assert False, 'expected a 3-D array to fail'
except ValueError as exc:
    assert str(exc) == 'Input must be 1- or 2-d.'
assert np.triu(sg).tolist() == [[0, 1, 2, 3], [0, 5, 6, 7], [0, 0, 10, 11]]
assert np.triu(sg, 1).tolist() == [[0, 1, 2, 3], [0, 0, 6, 7], [0, 0, 0, 11]]
assert np.tril(sg).tolist() == [[0, 0, 0, 0], [4, 5, 0, 0], [8, 9, 10, 0]]
assert np.tril(sg, -1).tolist() == [[0, 0, 0, 0], [4, 0, 0, 0], [8, 9, 0, 0]]
assert np.triu(sg * 0.5, -1).tolist() == [[0.0, 0.5, 1.0, 1.5], [2.0, 2.5, 3.0, 3.5], [0.0, 4.5, 5.0, 5.5]]
assert np.trace(sg) == 15
assert (sg * 0.5).trace() == 7.5
assert np.trace(sg.T) == 15
sd = sg.copy()
np.fill_diagonal(sd, -1)
assert sd.tolist() == [[-1, 1, 2, 3], [4, -1, 6, 7], [8, 9, -1, 11]]
st = np.zeros((4, 2))
np.fill_diagonal(st, 7.5)
assert st.tolist() == [[7.5, 0.0], [0.0, 7.5], [0.0, 0.0], [0.0, 0.0]]
sw = np.zeros((3, 3))
np.fill_diagonal(sw.T[::-1], 1)
assert sw.tolist() == [[0.0, 0.0, 1.0], [0.0, 1.0, 0.0], [1.0, 0.0, 0.0]]

# === broadcast_to, meshgrid and split ===
assert np.broadcast_to(sa[:3], (2, 3)).tolist() == [[0, 1, 2], [0, 1, 2]]
assert np.broadcast_to(5, (2, 2)).tolist() == [[5, 5], [5, 5]]
try:
    np.broadcast_to(sa, (2, 3))
    assert False, 'expected a shape that does not broadcast to fail'
except ValueError as exc:
    assert (
        str(exc)
        == 'operands could not be broadcast together with remapped shapes [original->remapped]: (6,)  and requested shape (2,3)'
    )
assert [axis.tolist() for axis in np.meshgrid(sa[:3], sa[:2])] == [[[0, 1, 2], [0, 1, 2]], [[0, 0, 0], [1, 1, 1]]]
assert [axis.tolist() for axis in np.meshgrid(sa[:3], sa[:2], indexing='ij')] == [
    [[0, 0], [1, 1], [2, 2]],
    [[0, 1], [0, 1], [0, 1]],
]
assert [m.shape for m in np.meshgrid(sa[:3], sa[:2], sa[:4])] == [(2, 3, 4), (2, 3, 4), (2, 3, 4)]
assert [axis.tolist() for axis in np.meshgrid(sf)] == [[1.5, -2.0, 3.0]]
assert len(np.meshgrid()) == 0
try:
    np.meshgrid(sa, indexing='zz')
    assert False, 'expected a bad indexing to fail'
except ValueError as exc:
    assert str(exc) == "Valid values for `indexing` are 'xy' and 'ij'."
assert [part.tolist() for part in np.split(sa, 3)] == [[0, 1], [2, 3], [4, 5]]
assert [part.tolist() for part in np.split(sa, [1, 4])] == [[0], [1, 2, 3], [4, 5]]
assert [part.tolist() for part in np.split(sg, 2, axis=1)] == [[[0, 1], [4, 5], [8, 9]], [[2, 3], [6, 7], [10, 11]]]
assert [part.tolist() for part in np.split(sa, [4, 2, 9])] == [[0, 1, 2, 3], [], [2, 3, 4, 5], []]
try:
    np.split(sa, 4)
    assert False, 'expected an uneven split to fail'
except ValueError as exc:
    assert str(exc) == 'array split does not result in an equal division'
try:
    np.split(sa, 0)
    assert False, 'expected no sections to fail'
except ZeroDivisionError as exc:
    assert str(exc) == 'division by zero'
assert [part.tolist() for part in np.array_split(sa, 4)] == [[0, 1], [2, 3], [4], [5]]
assert [part.shape for part in np.array_split(sg, 2)] == [(2, 4), (1, 4)]
assert [part.tolist() for part in np.array_split(sa, 8)] == [[0], [1], [2], [3], [4], [5], [], []]
sp = sa.copy()
np.split(sp, 2)[1][0] = -5
assert sp.tolist() == [0, 1, 2, -5, 4, 5]

# === logspace, outer, cross, diff, hypot and unravel_index ===
assert np.logspace(0, 3, 4).tolist() == [1.0, 10.0, 100.0, 1000.0]
assert np.logspace(0, 4, 5, base=2.0).tolist() == [1.0, 2.0, 4.0, 8.0, 16.0]
assert np.logspace(0, 1, 3, endpoint=False).tolist() == [1.0, 2.154434690031884, 4.641588833612778]
assert np.logspace(1, 2, 0).tolist() == []
assert np.outer(sa[:3], sa[:2]).tolist() == [[0, 0], [0, 1], [0, 2]]
assert np.outer(sf, sg[0]).tolist() == [[0.0, 1.5, 3.0, 4.5], [-0.0, -2.0, -4.0, -6.0], [0.0, 3.0, 6.0, 9.0]]
assert np.outer(sg[:2, :2], [1, 2]).shape == (4, 2)
assert np.cross([1, 2, 3], [4, 5, 6]).tolist() == [-3, 6, -3]
assert np.cross([1.0, 0, 0], [0, 1.0, 0]).tolist() == [0.0, 0.0, 1.0]
assert np.cross(sg[:, :3], [1, 0, 0]).tolist() == [[0, 2, -1], [0, 6, -5], [0, 10, -9]]
try:
    np.cross([1, 2, 3, 4], [1, 2, 3, 4])
    assert False, 'expected 4-component vectors to fail'
except ValueError as exc:
    assert (
        str(exc)
        == 'Both input arrays must be (arrays of) 3-dimensional vectors, but they are 4 and 4 dimensional instead.'
    )
assert np.diff(sa**2).tolist() == [1, 3, 5, 7, 9]
assert np.diff(sa**2, n=2).tolist() == [2, 2, 2, 2]
assert np.diff(sg, axis=0).tolist() == [[4, 4, 4, 4], [4, 4, 4, 4]]
assert np.diff(sg * 1.5).tolist() == [[1.5, 1.5, 1.5], [1.5, 1.5, 1.5], [1.5, 1.5, 1.5]]
assert np.diff(np.array([True, False, False, True])).tolist() == [True, False, True]
assert np.diff(sa, n=0).tolist() == [0, 1, 2, 3, 4, 5]
assert np.diff(sa[:1]).tolist() == []
assert np.diff(sa[:2], n=5).tolist() == []
try:
    np.diff(5)
    assert False, 'expected a 0-d array to fail'
except ValueError as exc:
    assert str(exc) == 'diff requires input that is at least one dimensional'
try:
    np.diff(sa, n=-1)
    assert False, 'expected a negative order to fail'
except ValueError as exc:
    assert str(exc) == 'order must be non-negative but got -1'
assert np.hypot(3, 4) == 5.0
assert np.hypot(sa[:3], 4.0).tolist() == [4.0, 4.123105625617661, 4.47213595499958]
assert np.hypot(sa[:2], sa[1:3]).dtype == np.float64
assert np.unravel_index(7, (3, 4)) == (1, 3)
assert [axis.tolist() for axis in np.unravel_index(np.array([0, 5, 11]), (3, 4))] == [[0, 1, 2], [0, 1, 3]]
assert np.unravel_index(sg.argmax(), sg.shape) == (2, 3)
try:
    np.unravel_index(12, (3, 4))
    assert False, 'expected an index out of bounds to fail'
except ValueError as exc:
    assert str(exc) == 'index 12 is out of bounds for array with size 12'

# === roll of views and empty arrays ===
assert np.roll(sg.T, 2).tolist() == [[7, 11, 0], [4, 8, 1], [5, 9, 2], [6, 10, 3]]
assert np.roll(sg.T, 1, axis=0).tolist() == [[3, 7, 11], [0, 4, 8], [1, 5, 9], [2, 6, 10]]
assert np.roll(sg[::-1, ::2], 1, axis=1).tolist() == [[10, 8], [6, 4], [2, 0]]
assert np.roll(sg[:, ::2], 3).tolist() == [[6, 8], [10, 0], [2, 4]]
assert np.roll(sa, 6).tolist() == [0, 1, 2, 3, 4, 5]
assert np.roll(np.zeros((0, 3)), 2).shape == (0, 3)
assert np.roll(np.array([]), 1).tolist() == []
assert np.roll(5, 1).tolist() == 5
assert np.roll(sa > 2, 1).tolist() == [True, False, False, False, True, True]

# === sort and argsort along an axis ===
ks = np.array([[3, 1, 2], [0, 5, 4], [6, 2, 2]])
assert np.sort(ks, axis=0).tolist() == [[0, 1, 2], [3, 2, 2], [6, 5, 4]]
assert np.sort(ks, 0).tolist() == [[0, 1, 2], [3, 2, 2], [6, 5, 4]]
assert np.sort(ks, axis=1).tolist() == [[1, 2, 3], [0, 4, 5], [2, 2, 6]]
assert np.sort(ks, axis=-1).tolist() == np.sort(ks).tolist()
assert np.sort(ks, axis=None).tolist() == [0, 1, 2, 2, 2, 3, 4, 5, 6]
assert np.sort(ks.T, axis=0).tolist() == [[1, 0, 2], [2, 4, 2], [3, 5, 6]]
assert np.sort(ks[::-1, ::2], axis=0).tolist() == [[0, 2], [3, 2], [6, 4]]
kt = np.array([[3, 1, 2], [0, 5, 4], [6, 8, 7]])
assert np.argsort(kt, axis=0).tolist() == [[1, 0, 0], [0, 1, 1], [2, 2, 2]]
assert kt.argsort(axis=1).tolist() == [[1, 2, 0], [0, 2, 1], [0, 2, 1]]
assert kt.argsort(axis=-2).tolist() == [[1, 0, 0], [0, 1, 1], [2, 2, 2]]
assert np.argsort(kt * 10 + 1, axis=None).tolist() == [3, 1, 2, 0, 5, 4, 6, 8, 7]
assert kt.T.argsort(axis=0).tolist() == [[1, 0, 0], [2, 2, 2], [0, 1, 1]]
kq = kt.copy()
kq.sort(axis=0)
assert kq.tolist() == [[0, 1, 2], [3, 5, 4], [6, 8, 7]]
kq.sort()
assert kq.tolist() == [[0, 1, 2], [3, 4, 5], [6, 7, 8]]
kr = kt.copy()
kr[:, 0].sort()
assert kr.tolist() == [[0, 1, 2], [3, 5, 4], [6, 8, 7]]
kd = np.array([[[2, 1], [0, 3]], [[1, 0], [5, 4]]])
assert np.sort(kd, axis=0).tolist() == [[[1, 0], [0, 3]], [[2, 1], [5, 4]]]
assert np.sort(kd, axis=1).tolist() == [[[0, 1], [2, 3]], [[1, 0], [5, 4]]]
assert np.argsort(kd, axis=1).tolist() == [[[1, 0], [0, 1]], [[0, 0], [1, 1]]]
assert np.sort(np.array([[2.5, np.nan], [np.nan, 1.0]]), axis=0).tolist()[0] == [2.5, 1.0]
assert np.sort(np.zeros((0, 3)), axis=0).shape == (0, 3)
assert np.argsort(np.array(5)).tolist() == [0]
try:
    np.sort(kt, axis=2)
    assert False, 'expected an axis out of bounds to fail'
except ValueError as exc:
    assert str(exc) == 'axis 2 is out of bounds for array of dimension 2'

# === delete with a mask, take with a 0-d index ===
assert np.delete(np.arange(5), np.array([True, False, True, False, False])).tolist() == [1, 3, 4]
assert np.delete(ks, [True, False, True], axis=0).tolist() == [[0, 5, 4]]
assert np.delete(ks, np.array([False, True, False]), axis=1).tolist() == [[3, 2], [0, 4], [6, 2]]
try:
    np.delete(np.arange(5), [True, False])
    assert False, 'expected a short mask to fail'
except ValueError as exc:
    assert str(exc) == 'boolean array argument obj to delete must be one dimensional and match the axis length of 5'
assert np.take(np.arange(5), np.array(3)) == 3
assert np.take(ks, np.array(1), axis=0).tolist() == [0, 5, 4]
assert np.arange(5).take(np.array(-1)) == 4
assert np.take(np.arange(5), [True, False]).tolist() == [1, 0]
assert np.diff(np.arange(5), 7).tolist() == []
assert np.diff(np.arange(12).reshape(3, 4), 5, axis=0).shape == (0, 4)

# === insert checks its axis; diff of an empty array; sort in place takes no None ===
try:
    np.insert(np.arange(3), 1, 9, axis=1)
    assert False, 'expected an axis error'
except ValueError as exc:
    assert str(exc) == 'axis 1 is out of bounds for array of dimension 1'
assert np.insert(np.arange(3), 1, 9, axis=-1).tolist() == [0, 9, 1, 2]
assert np.diff(np.zeros((0, 5)), 3, axis=1).shape == (0, 2)
assert np.diff(np.zeros((0, 5)), 9, axis=1).shape == (0, 0)
assert np.diff(np.zeros((0, 5), dtype=bool), 2, axis=0).dtype == np.bool_
for unsorted in [np.array([3, 1, 2]), np.array([[3, 1], [2, 0]])]:
    try:
        unsorted.sort(axis=None)
        assert False, 'expected sort in place to reject None'
    except TypeError as exc:
        assert str(exc) == "'NoneType' object cannot be interpreted as an integer"

# === delete and take out of range name their axis ===
for remove in [np.delete, np.take]:
    try:
        remove(np.zeros((2, 3)), 10, axis=1)
        assert False, 'expected an index out of range to fail'
    except IndexError as exc:
        assert str(exc) == 'index 10 is out of bounds for axis 1 with size 3'

# === any negative dimension is the unknown one ===
assert np.arange(6).reshape(2, -2).shape == (2, 3)
assert np.arange(6).reshape(-5).shape == (6,)
try:
    np.arange(6).reshape(-2, -3)
    assert False, 'expected two unknown dimensions to fail'
except ValueError as exc:
    assert str(exc) == 'can only specify one unknown dimension'

# === np.insert of values with more than one axis ===
try:
    np.insert(np.arange(6), 1, np.arange(12).reshape(3, 4))
    assert False, 'expected 2-D values to fail'
except ValueError as exc:
    assert str(exc) == 'could not broadcast input array from shape (3,4) into shape (3,)'
try:
    np.insert(np.arange(3), 1, [[9, 8]])
    assert False, 'expected a row of values to fail'
except ValueError as exc:
    assert str(exc) == 'could not broadcast input array from shape (2,) into shape (1,)'
assert np.insert(np.arange(3), 1, [[9]]).tolist() == [0, 9, 1, 2]
