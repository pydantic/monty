import numpy as np

a = np.arange(10)
grid = np.arange(12).reshape(3, 4)

# === integer indexing ===
assert a[0] == 0
assert a[9] == 9
assert a[-1] == 9
assert a[-10] == 0
assert grid[1, 2] == 6
assert grid[-1, -1] == 11
assert repr(grid[1]) == 'array([4, 5, 6, 7])'
assert repr(grid[-1]) == 'array([ 8,  9, 10, 11])'
assert np.array([1.5, 2.5])[1] == 2.5
assert np.array([True, False])[0] == True

# === slices ===
assert repr(a[2:5]) == 'array([2, 3, 4])'
assert repr(a[:3]) == 'array([0, 1, 2])'
assert repr(a[7:]) == 'array([7, 8, 9])'
assert repr(a[::3]) == 'array([0, 3, 6, 9])'
assert repr(a[::-1]) == 'array([9, 8, 7, 6, 5, 4, 3, 2, 1, 0])'
assert repr(a[8:2:-2]) == 'array([8, 6, 4])'
assert repr(a[-3:]) == 'array([7, 8, 9])'
assert repr(a[:-7]) == 'array([0, 1, 2])'
assert repr(a[5:100]) == 'array([5, 6, 7, 8, 9])'
assert repr(a[100:]) == 'array([], dtype=int64)'
assert repr(a[5:2]) == 'array([], dtype=int64)'
assert repr(a[:]) == 'array([0, 1, 2, 3, 4, 5, 6, 7, 8, 9])'
assert repr(a[2:8][1:3]) == 'array([3, 4])'
assert repr(a[::2][::-1]) == 'array([8, 6, 4, 2, 0])'
assert a[1::2][1] == 3

# === slices of 2-D arrays ===
assert repr(grid[:, 1]) == 'array([1, 5, 9])'
assert repr(grid[1, :]) == 'array([4, 5, 6, 7])'
assert repr(grid[:2, 1:3]) == 'array([[1, 2],\n       [5, 6]])'
assert repr(grid[::-1, ::2]) == 'array([[ 8, 10],\n       [ 4,  6],\n       [ 0,  2]])'
assert repr(grid[1:, -1]) == 'array([ 7, 11])'
assert repr(grid[:, :0]) == 'array([], shape=(3, 0), dtype=int64)'
assert repr(grid[1:2]) == 'array([[4, 5, 6, 7]])'

# === ellipsis and newaxis ===
assert repr(grid[..., 0]) == 'array([0, 4, 8])'
assert repr(grid[0, ...]) == 'array([0, 1, 2, 3])'
assert repr(grid[...]) == repr(grid)
assert grid[:, None].shape == (3, 1, 4)
assert grid[None].shape == (1, 3, 4)
assert grid[..., None].shape == (3, 4, 1)
assert a[None, :].shape == (1, 10)
assert a[:, np.newaxis].shape == (10, 1)
assert repr(a[:3, None]) == 'array([[0],\n       [1],\n       [2]])'
cube = np.arange(24).reshape(2, 3, 4)
assert cube[1, ..., 2].shape == (3,)
assert repr(cube[1, ..., 2]) == 'array([14, 18, 22])'
assert cube[..., 1, :].shape == (2, 4)
assert cube[0, 1, 2] == 6

# === operations on strided views ===
assert repr(a[::2] + a[1::2]) == 'array([ 1,  5,  9, 13, 17])'
assert repr(grid.T[1]) == 'array([1, 5, 9])'
assert repr(grid[:, 1] * 2) == 'array([ 2, 10, 18])'
assert grid[:, ::2].sum() == 30
assert grid.T.tolist() == [[0, 4, 8], [1, 5, 9], [2, 6, 10], [3, 7, 11]]
assert repr(grid.T + 0) == 'array([[ 0,  4,  8],\n       [ 1,  5,  9],\n       [ 2,  6, 10],\n       [ 3,  7, 11]])'
assert repr(a[::-1].copy()) == 'array([9, 8, 7, 6, 5, 4, 3, 2, 1, 0])'

# === boolean masks ===
assert repr(a[a > 6]) == 'array([7, 8, 9])'
assert repr(a[a % 2 == 0]) == 'array([0, 2, 4, 6, 8])'
assert repr(a[(a > 2) & (a < 6)]) == 'array([3, 4, 5])'
assert repr(a[a > 100]) == 'array([], dtype=int64)'
assert repr(a[a >= 0]) == repr(a)
assert repr(grid[grid > 8]) == 'array([ 9, 10, 11])'
assert repr(grid[grid % 5 == 0]) == 'array([ 0,  5, 10])'
values = np.array([1.5, -2.0, 3.5])
assert repr(values[values > 0]) == 'array([1.5, 3.5])'
assert repr(values[np.array([True, False, True])]) == 'array([1.5, 3.5])'
flags = np.array([True, False, True])
assert repr(flags[flags]) == 'array([ True,  True])'
assert repr(a[::2][a[::2] > 3]) == 'array([4, 6, 8])'

# === iteration ===
assert list(np.array([1, 2, 3])) == [1, 2, 3]
assert [float(x) for x in np.array([1.5, 2.5])] == [1.5, 2.5]
assert [row.tolist() for row in grid] == [[0, 1, 2, 3], [4, 5, 6, 7], [8, 9, 10, 11]]
assert sum(np.array([1, 2, 3])) == 6
assert max(np.array([1, 5, 3])) == 5
assert sorted(np.array([3, 1, 2])) == [1, 2, 3]
total = 0
for value in a:
    total += value
assert total == 45
first, second = np.array([7, 8])
assert first == 7
assert second == 8
assert [x for x in np.zeros(0)] == []

# === membership ===
assert 3 in a
assert 30 not in a
assert 2.0 in a
assert 2.5 not in a

# === conversions of 0-d arrays ===
assert float(np.array(3)) == 3.0
assert int(np.array(2.9)) == 2

# === errors ===
try:
    a[10]
    assert False, 'expected an index error'
except IndexError as exc:
    assert str(exc) == 'index 10 is out of bounds for axis 0 with size 10'
try:
    a[-11]
    assert False, 'expected an index error'
except IndexError as exc:
    assert str(exc) == 'index -11 is out of bounds for axis 0 with size 10'
try:
    grid[0, 4]
    assert False, 'expected an index error'
except IndexError as exc:
    assert str(exc) == 'index 4 is out of bounds for axis 1 with size 4'
try:
    a[0, 0]
    assert False, 'expected too many indices'
except IndexError as exc:
    assert str(exc) == 'too many indices for array: array is 1-dimensional, but 2 were indexed'
try:
    grid[..., 0, ...]
    assert False, 'expected an ellipsis error'
except IndexError as exc:
    assert str(exc) == "an index can only have a single ellipsis ('...')"
try:
    a[::0]
    assert False, 'expected a zero step error'
except ValueError as exc:
    assert str(exc) == 'slice step cannot be zero'
try:
    a[np.array([True, False])]
    assert False, 'expected a mask shape error'
except IndexError as exc:
    assert (
        str(exc)
        == 'boolean index did not match indexed array along axis 0; size of axis is 10 but size of corresponding boolean axis is 2'
    )
try:
    a['x']
    assert False, 'expected an invalid index error'
except IndexError as exc:
    assert (
        str(exc)
        == 'only integers, slices (`:`), ellipsis (`...`), numpy.newaxis (`None`) and integer or boolean arrays are valid indices'
    )
try:
    len(np.array(5))
    assert False, 'expected len of 0-d to fail'
except TypeError as exc:
    assert str(exc) == 'len() of unsized object'
try:
    iter(np.array(5))
    assert False, 'expected iteration over 0-d to fail'
except TypeError as exc:
    assert str(exc) == 'iteration over a 0-d array'
try:
    float(np.array([1.0, 2.0]))
    assert False, 'expected a conversion error'
except TypeError as exc:
    assert str(exc) == 'only 0-dimensional arrays can be converted to Python scalars'

# === masks that keep whole runs, none of a run, or a mix ===
s = np.arange(37)
assert s[s < 0].tolist() == []
assert s[s >= 0].tolist() == s.tolist()
assert s[s % 2 == 0].tolist() == list(range(0, 37, 2))
assert s[(s < 9) | (s > 30)].tolist() == [0, 1, 2, 3, 4, 5, 6, 7, 8, 31, 32, 33, 34, 35, 36]
assert s[s % 7 == 3].tolist() == [3, 10, 17, 24, 31]
assert s[::-1][s % 5 == 0].tolist() == [36, 31, 26, 21, 16, 11, 6, 1]
sf = s * 0.5
assert sf[s > 33].tolist() == [17.0, 17.5, 18.0]
sb = s % 3 == 0
assert sb[s < 5].tolist() == [True, False, False, True, False]

# === a step too large to multiply into a stride ===
big = 9223372036854775807
assert repr(np.arange(2)[1::big]) == 'array([1])'
assert repr(np.arange(8)[::2][1::big]) == 'array([2])'
assert repr(np.arange(8)[::2][::-big]) == 'array([6])'
assert np.arange(8)[::2][5::big].tolist() == []

# === an all-false mask ===
assert s[s > 99].tolist() == []
assert s[s > 99].dtype == s.dtype

# === indexing with an integer array or a list ===
v = np.array([10.0, 20.0, 30.0, 40.0, 50.0])
grid = np.arange(12).reshape(3, 4)
assert (v[[0, 2, 4]]).tolist() == [10.0, 30.0, 50.0]
assert (v[np.array([4, 4, 0])]).tolist() == [50.0, 50.0, 10.0]
assert (v[[-1, -2]]).tolist() == [50.0, 40.0]
assert (v[np.array([[0, 1], [3, 4]])]).tolist() == [[10.0, 20.0], [40.0, 50.0]]
assert v[[0, 2]].dtype == np.float64
assert (grid[[2, 0]]).tolist() == [[8, 9, 10, 11], [0, 1, 2, 3]]
assert (grid[np.array([1, 1])]).tolist() == [[4, 5, 6, 7], [4, 5, 6, 7]]
assert grid[np.array([[0], [2]])].shape == (2, 1, 4)
assert (grid.T[[0, 3]]).tolist() == [[0, 4, 8], [3, 7, 11]]
assert (v[::2][[0, 2]]).tolist() == [10.0, 50.0]
assert (v[::-1][[0, 1]]).tolist() == [50.0, 40.0]
assert (v[np.argsort(-v)]).tolist() == [50.0, 40.0, 30.0, 20.0, 10.0]
assert (v[np.where(v > 25)[0]]).tolist() == [30.0, 40.0, 50.0]
assert (grid.ravel()[np.flatnonzero(grid.ravel() % 2)]).tolist() == [1, 3, 5, 7, 9, 11]
assert (v[[True, False, True, False, True]]).tolist() == [10.0, 30.0, 50.0]
assert (v[[]]).tolist() == []
assert v[[]].dtype == np.float64
assert grid[[]].shape == (0, 4)
assert (v[np.array([], dtype=int)]).tolist() == []
assert ((v > 15)[[0, 1]]).tolist() == [False, True]
assert grid[[0, 0, 0]].shape == (3, 4)
# a 1-D mask over an array with more axes selects rows
assert (grid[np.array([True, False, True])]).tolist() == [[0, 1, 2, 3], [8, 9, 10, 11]]
assert (grid[grid[:, 0] > 3]).tolist() == [[4, 5, 6, 7], [8, 9, 10, 11]]
assert grid[grid[:, 1] > 100].shape == (0, 4)
assert (grid.T[[True, False, False, True]]).tolist() == [[0, 4, 8], [3, 7, 11]]
assert grid[[False, True, False]].shape == (1, 4)
picked = v[[0, 1]]
picked[0] = -1.0
# the result is a copy
assert v[0] == 10.0
try:
    v[[5]]
    assert False, 'expected an index error'
except IndexError as exc:
    assert str(exc) == 'index 5 is out of bounds for axis 0 with size 5'
try:
    v[[-6]]
    assert False, 'expected an index error'
except IndexError as exc:
    assert str(exc) == 'index -6 is out of bounds for axis 0 with size 5'
try:
    v[np.array([0.5])]
    assert False, 'expected a float index to fail'
except IndexError as exc:
    assert str(exc) == 'arrays used as indices must be of integer (or boolean) type'
try:
    np.array(3)[[0]]
    assert False, 'expected a 0-d index error'
except IndexError as exc:
    assert str(exc) == 'too many indices for array: array is 0-dimensional, but 1 were indexed'
try:
    grid[np.array([True, False])]
    assert False, 'expected a mask length error'
except IndexError as exc:
    assert (
        str(exc)
        == 'boolean index did not match indexed array along axis 0; size of axis is 3 but size of corresponding boolean axis is 2'
    )

# === a 0-d index array selects one element or row ===
assert v[np.array(1)] == 20.0
assert np.shape(v[np.array(1)]) == ()
assert grid[np.array(1)].tolist() == [4, 5, 6, 7]

# === negative and repeated indices in an index array ===
assert v[np.array([0, -1, 2, -5])].tolist() == [10.0, 50.0, 30.0, 10.0]
assert v[::-1][[0, 1]].tolist() == [50.0, 40.0]
assert v[np.array([[0, 1], [-1, -2]])].tolist() == [[10.0, 20.0], [50.0, 40.0]]
try:
    v[np.array([0, -6])]
    assert False, 'expected a negative index out of bounds to fail'
except IndexError as exc:
    assert str(exc) == 'index -6 is out of bounds for axis 0 with size 5'

# === nonzero of one and two axes ===
assert [axis.tolist() for axis in np.nonzero(v > 25)] == [[2, 3, 4]]
assert [axis.tolist() for axis in np.nonzero(grid % 3 == 0)] == [[0, 0, 1, 2], [0, 3, 2, 1]]
assert [axis.tolist() for axis in np.nonzero(np.zeros(3))] == [[]]

# === where with scalars on either side ===
keep = v > 25
assert np.where(keep, v, 0.0).tolist() == [0.0, 0.0, 30.0, 40.0, 50.0]
assert np.where(keep, -1.0, v).tolist() == [10.0, 20.0, -1.0, -1.0, -1.0]
assert np.where(keep, 1, 0).tolist() == [0, 0, 1, 1, 1]
assert np.where(keep, v, v * 2).tolist() == [20.0, 40.0, 30.0, 40.0, 50.0]
assert np.where(keep, np.arange(5), 0.5).tolist() == [0.5, 0.5, 2.0, 3.0, 4.0]
assert np.where(keep[::2], v[::2], 0.0).tolist() == [0.0, 30.0, 50.0]
assert np.where(True, v, 0.0).tolist() == [10.0, 20.0, 30.0, 40.0, 50.0]

# === index arrays inside a tuple ===
pg = np.arange(12).reshape(3, 4)
assert pg[[0, 2], [1, 3]].tolist() == [1, 11]
assert pg[np.arange(3), np.array([0, 2, 1])].tolist() == [0, 6, 9]
assert pg[:, [0, 2]].tolist() == [[0, 2], [4, 6], [8, 10]]
assert pg[1:, [3, 0]].tolist() == [[7, 4], [11, 8]]
assert pg[[2, 0], 1:3].tolist() == [[9, 10], [1, 2]]
assert pg[[0, 2], 1].tolist() == [1, 9]
assert pg[1, [0, -1]].tolist() == [4, 7]
assert pg[np.array([True, False, True]), 1].tolist() == [1, 9]
assert pg[pg[:, 0] > 0, 2].tolist() == [6, 10]
assert pg[:, np.array([True, False, False, True])].tolist() == [[0, 3], [4, 7], [8, 11]]
assert pg[[0, 1], [2]].tolist() == [2, 6]
assert pg[..., [1, 0]].tolist() == [[1, 0], [5, 4], [9, 8]]
assert pg[[2, 0], ...].tolist() == [[8, 9, 10, 11], [0, 1, 2, 3]]
assert pg.T[[0, 3], [1, 2]].tolist() == [4, 11]
assert pg[::-1, [0, 1]].tolist() == [[8, 9], [4, 5], [0, 1]]
assert pg[::2, ::-1][[1, 0], [0, 3]].tolist() == [11, 0]
assert pg[[], []].tolist() == []
assert pg[[1], :].shape == (1, 4)
assert pg[:, [1]].tolist() == [[1], [5], [9]]
assert (pg * 0.5)[[0, 1], [1, 0]].tolist() == [0.5, 2.0]
assert (pg > 5)[[0, 2], [0, 0]].tolist() == [False, True]
pc = np.arange(24).reshape(2, 3, 4)
assert pc[[0, 1], [1, 2], [3, 0]].tolist() == [7, 20]
assert pc[:, [0, 2], [1, 3]].tolist() == [[1, 11], [13, 23]]
assert pc[:, :, [0, 2]].shape == (2, 3, 2)
assert pc[:, :, [3, 0]].tolist()[1] == [[15, 12], [19, 16], [23, 20]]
assert pc[0, [0, 2]].tolist() == [[0, 1, 2, 3], [8, 9, 10, 11]]
assert pc[[1, 0], 1, 2].tolist() == [18, 6]
assert pc[:, [1], 2].tolist() == [[6], [18]]
assert pc[[1, 0], [0, 2]].tolist() == [[12, 13, 14, 15], [8, 9, 10, 11]]
assert pc[..., [0, 1], [2, 3]].tolist() == [[2, 7], [14, 19]]
try:
    pg[[0, 3], [0, 1]]
    assert False, 'expected an index out of bounds to fail'
except IndexError as exc:
    assert str(exc) == 'index 3 is out of bounds for axis 0 with size 3'
try:
    pg[[0, 1], [0, 1, 2]]
    assert False, 'expected index arrays of different lengths to fail'
except IndexError as exc:
    assert str(exc) == 'shape mismatch: indexing arrays could not be broadcast together with shapes (2,) (3,) '
try:
    pg[[0, 1], [0, 1], [0, 1]]
    assert False, 'expected too many indices to fail'
except IndexError as exc:
    assert str(exc) == 'too many indices for array: array is 2-dimensional, but 3 were indexed'

# === an index array out of range names its axis ===
try:
    pg[:, [5]]
    assert False, 'expected a column out of range to fail'
except IndexError as exc:
    assert str(exc) == f'index 5 is out of bounds for axis 1 with size {pg.shape[1]}'

# === a float array is no index, even an empty one ===
for key in [np.array([]), (slice(None), np.array([]))]:
    try:
        np.zeros((2, 3))[key]
        assert False, 'expected a float index array to fail'
    except IndexError as exc:
        assert str(exc) == 'arrays used as indices must be of integer (or boolean) type'
try:
    np.zeros(3)[np.array([])] = 1
    assert False, 'expected a float index array to fail'
except IndexError as exc:
    assert str(exc) == 'arrays used as indices must be of integer (or boolean) type'
assert np.zeros(3)[[]].tolist() == []

# === tuples as index arrays inside a tuple ===
grid = np.arange(6).reshape(2, 3)
assert grid[(0, 1), (1, 2)].tolist() == [1, 5]
assert grid[[0, 1], (1, 2)].tolist() == [1, 5]
assert grid[:, (1, 2)].tolist() == [[1, 2], [4, 5]]
grid[(0, 1), (1, 2)] += 10
assert grid.tolist() == [[0, 11, 2], [3, 4, 15]]
