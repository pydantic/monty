import numpy as np

# === nan-aware reductions ===
ta = np.arange(6)
tg = np.arange(12).reshape(3, 4)
tf = np.array([1.5, np.nan, 3.0, -2.0])
tn = np.array([[1.0, np.nan, 3.0], [np.nan, np.nan, 6.0]])
assert np.nansum(tf) == 2.5
assert np.nanmean(tf) == 0.8333333333333334
assert np.nanmin(tf) == -2.0
assert np.nanmax(tf) == 3.0
assert np.nansum(tn, axis=0).tolist() == [1.0, 0.0, 9.0]
assert np.nanmean(tn, axis=1).tolist() == [2.0, 6.0]
assert np.nanmin(tn, axis=1).tolist() == [1.0, 6.0]
assert np.nanmax(tn, axis=1).tolist() == [3.0, 6.0]
assert np.nanmean(ta) == 2.5
assert np.nansum(tg, axis=1).tolist() == [6, 22, 38]
assert np.nanmax(tg) == 11
assert np.nansum(np.array([np.nan])) == 0.0
assert np.nansum(tn, axis=0).dtype == np.float64
assert np.count_nonzero(tg % 3) == 8
assert np.count_nonzero(tg % 3, axis=0).tolist() == [2, 2, 2, 2]
assert np.count_nonzero(tf) == 4
assert np.count_nonzero([[0, 1], [0, 0]], axis=1).tolist() == [1, 0]

# === percentile, quantile, median and average ===
assert np.percentile(ta, 50) == 2.5
assert np.percentile(tf[::2], 25) == 1.875
assert np.percentile(tg, [0, 10, 33.3, 90, 100]).tolist() == [0.0, 1.1, 3.6629999999999994, 9.9, 11.0]
assert str(np.percentile(tf, 50)) == 'nan'
assert np.percentile([7], 30) == 7.0
assert np.percentile(ta, [[25], [75]]).shape == (2, 1)
assert np.quantile(ta * 1.1, 0.37) == 2.035
assert np.quantile(tg, [0.5, 0.999]).tolist() == [5.5, 10.989]
try:
    np.percentile(ta, 101)
    assert False, 'expected a percentile out of range to fail'
except ValueError as exc:
    assert str(exc) == 'Percentiles must be in the range [0, 100]'
try:
    np.quantile(ta, -0.1)
    assert False, 'expected a quantile out of range to fail'
except ValueError as exc:
    assert str(exc) == 'Quantiles must be in the range [0, 1]'
try:
    np.quantile(np.array([]), 0.5)
    assert False, 'expected an empty array to fail'
except IndexError as exc:
    assert str(exc) == 'index -1 is out of bounds for axis 0 with size 0'
assert np.median(tg, axis=0).tolist() == [4.0, 5.0, 6.0, 7.0]
assert np.median(tg * 1.5, axis=1).tolist() == [2.25, 8.25, 14.25]
assert np.median(tg) == 5.5
assert repr(np.median(tn, axis=0)) == 'array([nan, nan, 4.5])'
assert np.median(tg, axis=-1).tolist() == [1.5, 5.5, 9.5]
assert repr(np.median(np.zeros((0, 3)), axis=0)) == 'array([nan, nan, nan])'
assert np.average(ta) == 2.5
assert np.average(ta, weights=ta) == 3.6666666666666665
assert np.average(tg, axis=0).tolist() == [4.0, 5.0, 6.0, 7.0]
assert np.average(tg, weights=tg) == 7.666666666666667
assert np.average([1.0, 2.0], weights=[3, 1]) == 1.25
try:
    np.average(ta, weights=np.zeros(6))
    assert False, 'expected weights summing to zero to fail'
except ZeroDivisionError as exc:
    assert str(exc) == "Weights sum to zero, can't be normalized"

# === bincount and histogram ===
assert np.bincount([0, 1, 1, 3]).tolist() == [1, 2, 0, 1]
assert np.bincount(np.array([1, 1]), minlength=5).tolist() == [0, 2, 0, 0, 0]
assert np.bincount([0, 1, 1], weights=[0.5, 1.0, 2.0]).tolist() == [0.5, 3.0]
assert np.bincount([]).tolist() == []
assert np.bincount([2], minlength=1).tolist() == [0, 0, 1]
assert np.bincount([True, False, True]).tolist() == [1, 2]
try:
    np.bincount([1, -1])
    assert False, 'expected a negative element to fail'
except ValueError as exc:
    assert str(exc) == "'list' argument must have no negative elements"
try:
    np.bincount([1.5])
    assert False, 'expected a float element to fail'
except TypeError as exc:
    assert str(exc) == "Cannot cast array data from dtype('float64') to dtype('int64') according to the rule 'safe'"
try:
    np.bincount(tg)
    assert False, 'expected a 2-D array to fail'
except ValueError as exc:
    assert str(exc) == 'object too deep for desired array'
try:
    np.bincount([1, 2], weights=[1.0])
    assert False, 'expected mismatched weights to fail'
except ValueError as exc:
    assert str(exc) == "The weights and list don't have the same length."
assert [axis.tolist() for axis in np.histogram([1, 2, 1, 4, 5, 5, 5])] == [
    [2, 0, 1, 0, 0, 0, 0, 1, 0, 3],
    [1.0, 1.4, 1.8, 2.2, 2.6, 3.0, 3.4000000000000004, 3.8000000000000003, 4.2, 4.6, 5.0],
]
assert [axis.tolist() for axis in np.histogram(ta, bins=3)] == [
    [2, 2, 2],
    [0.0, 1.6666666666666667, 3.3333333333333335, 5.0],
]
assert [axis.tolist() for axis in np.histogram(ta * 0.37, bins=4, range=(0, 2))] == [
    [2, 1, 2, 1],
    [0.0, 0.5, 1.0, 1.5, 2.0],
]
assert [axis.tolist() for axis in np.histogram(ta, bins=[0, 2, 4, 5])] == [[2, 2, 2], [0, 2, 4, 5]]
assert [axis.tolist() for axis in np.histogram([3.0, 3.0], bins=2)] == [[0, 2], [2.5, 3.0, 3.5]]
assert [axis.tolist() for axis in np.histogram([], bins=2)] == [[0, 0], [0.0, 0.5, 1.0]]
assert [axis.tolist() for axis in np.histogram(tg, 5)] == [
    [3, 2, 2, 2, 3],
    [0.0, 2.2, 4.4, 6.6000000000000005, 8.8, 11.0],
]
assert [axis.tolist() for axis in np.histogram([0.1, 0.2, 0.3, 0.7], bins=[0.0, 0.2, 0.3, 1.0])] == [
    [1, 1, 2],
    [0.0, 0.2, 0.3, 1.0],
]
assert (np.histogram(np.arange(100) * 0.01, bins=7)[0]).tolist() == [15, 14, 14, 14, 14, 14, 15]
try:
    np.histogram(tf)
    assert False, 'expected a nan to fail'
except ValueError as exc:
    assert str(exc) == 'autodetected range of [nan, nan] is not finite'
try:
    np.histogram(ta, bins=0)
    assert False, 'expected no bins to fail'
except ValueError as exc:
    assert str(exc) == '`bins` must be positive, when an integer'
try:
    np.histogram(ta, bins=[3, 1])
    assert False, 'expected decreasing bins to fail'
except ValueError as exc:
    assert str(exc) == '`bins` must increase monotonically, when an array'
try:
    np.histogram(ta, range=(5, 1))
    assert False, 'expected a backwards range to fail'
except ValueError as exc:
    assert str(exc) == 'max must be larger than min in range parameter.'

# === interp and convolve ===
assert np.interp(2.5, [1, 2, 3], [10.0, 20.0, 40.0]) == 30.0
assert np.interp([0, 1, 1.5, 3, 9], [1, 2, 3], [10.0, 20.0, 40.0]).tolist() == [10.0, 10.0, 15.0, 40.0, 40.0]
assert str(np.interp(np.nan, [1, 2], [1.0, 2.0])) == 'nan'
assert np.interp(tg * 0.25, [0, 1, 3], [0.0, 10.0, -6.0]).tolist() == [
    [0.0, 2.5, 5.0, 7.5],
    [10.0, 8.0, 6.0, 4.0],
    [2.0, 0.0, -2.0, -4.0],
]
assert np.interp([0.5], [0, 1], [3, 7]).tolist() == [5.0]
try:
    np.interp(1, [1, 2], [1])
    assert False, 'expected mismatched points to fail'
except ValueError as exc:
    assert str(exc) == 'fp and xp are not of the same length.'
try:
    np.interp(1, [], [])
    assert False, 'expected no points to fail'
except ValueError as exc:
    assert str(exc) == 'array of sample points is empty'
assert np.convolve([1, 2, 3], [0, 1, 0.5]).tolist() == [0.0, 1.0, 2.5, 4.0, 1.5]
assert np.convolve([1, 2, 3], [0, 1, 0.5], 'same').tolist() == [1.0, 2.5, 4.0]
assert np.convolve([1, 2, 3], [0, 1, 0.5], mode='valid').tolist() == [2.5]
assert np.convolve(ta, [1, 1, 1], 'valid').tolist() == [3, 6, 9, 12]
assert np.convolve([1, 1], ta, 'same').tolist() == [0, 1, 3, 5, 7, 9]
assert np.convolve(ta, [2]).tolist() == [0, 2, 4, 6, 8, 10]
assert np.convolve([1, 2, 3, 4], [1, 1], 'same').tolist() == [1, 3, 5, 7]
try:
    np.convolve([], [1])
    assert False, 'expected an empty array to fail'
except ValueError as exc:
    assert str(exc) == 'a cannot be empty'
try:
    np.convolve([1], [1], 'wide')
    assert False, 'expected a bad mode to fail'
except ValueError as exc:
    assert str(exc) == "mode must be one of 'valid', 'same', or 'full' (got 'wide')"

# === searchsorted, digitize, isin, lexsort and argwhere ===
assert np.searchsorted([1, 2, 2, 3], 2) == 1
assert np.searchsorted([1, 2, 2, 3], 2, side='right') == 3
assert np.searchsorted(ta, [-1, 2.5, 9]).tolist() == [0, 3, 6]
assert ta.searchsorted(3) == 3
assert ta.searchsorted([[0, 5]], side='right').tolist() == [[1, 6]]
assert np.searchsorted([1.0, np.nan], np.nan) == 1
try:
    np.searchsorted(ta, 1, side='middle')
    assert False, 'expected a bad side to fail'
except ValueError as exc:
    assert str(exc) == "search side must be 'left' or 'right' (got 'middle')"
assert np.digitize([0.2, 6.4, 3.0, 1.6], [0.0, 1.0, 2.5, 4.0, 10.0]).tolist() == [1, 4, 3, 2]
assert np.digitize([1.0, 2.5], [0.0, 1.0, 2.5], right=True).tolist() == [1, 2]
assert np.digitize([0.2, 6.4, 3.0], [10.0, 4.0, 1.0]).tolist() == [3, 1, 2]
assert np.digitize(3, [1, 2, 5]) == 2
try:
    np.digitize([1], [1, 3, 2])
    assert False, 'expected unsorted bins to fail'
except ValueError as exc:
    assert str(exc) == 'bins must be monotonically increasing or decreasing'
assert np.isin(tg, [1, 5, 99]).tolist() == [
    [False, True, False, False],
    [False, True, False, False],
    [False, False, False, False],
]
assert np.isin(tf, [np.nan, 3.0]).tolist() == [False, False, True, False]
assert np.isin(3, [1, 3]) == True
assert np.isin(ta, []).tolist() == [False, False, False, False, False, False]
assert np.isin([1.0, 2.5], [1, 2]).tolist() == [True, False]
assert np.lexsort((np.array([9, 4, 0, 4, 0]), np.array([1, 5, 1, 4, 3]))).tolist() == [2, 0, 4, 3, 1]
assert np.lexsort([np.array([3.0, 1.0, 2.0]), np.array([1, 1, 0])]).tolist() == [2, 1, 0]
assert np.lexsort([[2, 1, 2, 1]]).tolist() == [1, 3, 0, 2]
assert np.argwhere(tg % 5 == 0).tolist() == [[0, 0], [1, 1], [2, 2]]
assert np.argwhere(ta > 3).tolist() == [[4], [5]]
assert np.argwhere(np.zeros((2, 2))).shape == (0, 2)

# === nan_to_num, cov and corrcoef ===
tx = np.array([1.0, 2.0, 4.0, 7.0])
ty = np.array([1.0, 3.0, 3.5, 9.0])
assert np.nan_to_num(np.array([np.nan, np.inf, -np.inf, 1.5])).tolist() == [
    0.0,
    1.7976931348623157e308,
    -1.7976931348623157e308,
    1.5,
]
assert np.nan_to_num(np.array([np.nan, np.inf, -np.inf]), nan=-1, posinf=9, neginf=-9).tolist() == [-1.0, 9.0, -9.0]
assert np.nan_to_num(ta).tolist() == [0, 1, 2, 3, 4, 5]
assert np.nan_to_num(np.nan) == 0.0


# These go through a matrix product, whose last bit depends on NumPy's build.
def near(actual, expected):
    return bool(np.allclose(actual, expected, rtol=1e-14, atol=0.0))


assert near(np.cov(tx, ty), [[7.0, 8.75], [8.75, 11.729166666666666]])
assert near(np.cov(tx), 7.0)
assert near(np.cov(np.array([[1.0, 2.0, 4.0], [0.5, 0.1, 0.9]])), [[2.333333333333333, 0.4], [0.4, 0.16]])
assert near(np.cov([1, 2, 3], [1, 2, 4]), [[1.0, 1.5], [1.5, 2.333333333333333]])
assert near(np.corrcoef(tx, tx * 2), [[1.0, 1.0], [1.0, 1.0]])
assert near(np.corrcoef(tx, -tx)[0, 1], -1.0)
assert np.corrcoef(np.array([[1.0, 2.0, 4.0], [1.0, 2.0, 4.0], [3.0, 2.0, 0.0]])).shape == (3, 3)
assert near(np.corrcoef(tx), 1.0)

# === unique with its optional results ===
assert np.unique([3, 1, 3, 2, 1]).tolist() == [1, 2, 3]
assert [axis.tolist() for axis in np.unique([3, 1, 3, 2, 1], return_counts=True)] == [[1, 2, 3], [2, 1, 2]]
assert [axis.tolist() for axis in np.unique([3, 1, 3, 2, 1], return_index=True)] == [[1, 2, 3], [1, 3, 0]]
assert [axis.tolist() for axis in np.unique([3, 1, 3, 2, 1], return_inverse=True)] == [[1, 2, 3], [2, 0, 2, 1, 0]]
assert np.unique(tg % 3, return_inverse=True)[1].shape == (3, 4)
assert [axis.tolist() for axis in np.unique(tg % 3, return_index=True, return_counts=True)] == [
    [0, 1, 2],
    [0, 1, 2],
    [4, 4, 4],
]
assert [
    part.tolist()
    for part in np.unique(np.array([3.0, 1.0, 3.0]), return_index=True, return_inverse=True, return_counts=True)
] == [[1.0, 3.0], [1, 0], [1, 0, 1], [1, 2]]
assert (np.unique(np.array([2.0, np.nan, np.nan]), return_counts=True)[1]).tolist() == [1, 2]
assert (np.unique([], return_counts=True)[1]).tolist() == []

# === linalg.norm ===
assert np.linalg.norm([3.0, 4.0]) == 5.0
assert near(np.linalg.norm(tg), 22.494443758403985)
assert np.linalg.norm(tg, axis=1).tolist() == [3.7416573867739413, 11.224972160321824, 19.131126469708992]
assert np.linalg.norm(tg * 0.5, axis=0).tolist() == [
    4.47213595499958,
    5.172040216394301,
    5.916079783099616,
    6.689544080129826,
]
assert np.linalg.norm([3.0, -4.0], 1) == 7.0
assert np.linalg.norm([3.0, -4.0], np.inf) == 4.0
assert np.linalg.norm([3.0, -4.0], -np.inf) == 3.0
assert np.linalg.norm([3.0, -4.0], ord=2) == 5.0
assert near(np.linalg.norm(tg, 'fro'), 22.494443758403985)
assert np.linalg.norm(tg, ord=1, axis=0).tolist() == [12.0, 15.0, 18.0, 21.0]
assert np.linalg.norm([]) == 0.0
assert np.linalg.norm(5) == 5.0

# === cov and corrcoef of views ===
cvw = np.array([[0.0, 9.0, 2.0, 9.0, 4.0], [1.0, 9.0, 1.0, 9.0, 4.0], [6.0, 9.0, 3.0, 9.0, 0.0]])
cvt = np.array([[0.0, 1.0, 6.0], [2.0, 1.0, 3.0], [4.0, 4.0, 0.0]])
cvc = [[4.0, 3.0, -6.0], [3.0, 3.0, -4.5], [-6.0, -4.5, 9.0]]
assert np.cov(cvw[:, ::2]).tolist() == cvc
assert np.cov(cvt.T).tolist() == cvc
assert np.cov(cvt.T[::-1]).tolist() == [[9.0, -4.5, -6.0], [-4.5, 3.0, 3.0], [-6.0, 3.0, 4.0]]
assert float(np.cov(cvt[:, 2])) == 9.0
assert np.cov(cvt[:, 0], cvw[2, ::2]).tolist() == [[4.0, -6.0], [-6.0, 9.0]]
assert np.cov(cvt.T[:2], cvt[:, 2]).tolist() == cvc
assert np.corrcoef(cvw[::2, ::2]).tolist() == [[1.0, -1.0], [-1.0, 1.0]]
assert np.corrcoef(cvt.T[::2]).tolist() == [[1.0, -1.0], [-1.0, 1.0]]

# === keepdims and several axes ===
kn = np.array([[3.0, 4.0], [6.0, 8.0]])
assert np.linalg.norm(kn, axis=1, keepdims=True).tolist() == [[5.0], [10.0]]
assert np.linalg.norm(np.array([[3.0, 4.0], [0.0, 0.0]]), axis=(0, 1)) == 5.0
assert np.linalg.norm(kn, ord=1, axis=0, keepdims=True).tolist() == [[9.0, 12.0]]
assert np.linalg.norm(kn, keepdims=True).shape == (1, 1)
assert np.nanmean(np.array([[1.0, np.nan], [3.0, 5.0]]), axis=0, keepdims=True).tolist() == [[2.0, 5.0]]
assert np.nansum(np.array([[1.0, np.nan], [3.0, 5.0]]), axis=(0, 1)) == 9.0
assert np.nanmax(np.array([[1.0, np.nan], [3.0, 5.0]]), axis=1, keepdims=True).tolist() == [[1.0], [5.0]]
km = np.arange(12).reshape(3, 4)
assert np.median(km, axis=1, keepdims=True).tolist() == [[1.5], [5.5], [9.5]]
assert np.median(km, axis=(0, 1)) == 5.5
assert np.median(km, keepdims=True).tolist() == [[5.5]]
assert np.count_nonzero(km > 3, axis=1, keepdims=True).tolist() == [[0], [4], [4]]
assert np.count_nonzero(km > 3, axis=(0, 1)) == 8

assert np.argwhere(5).shape == (1, 0)
assert np.argwhere(0.0).shape == (0, 0)

# === a weighted average of large ints does not wrap ===
assert float(np.average(np.array([2**62, 2**62]), weights=np.array([4, 4]))) == 4.611686018427388e18

# === lexsort needs a key ===
try:
    np.lexsort([])
    assert False, 'expected no keys to fail'
except TypeError as exc:
    assert str(exc) == 'need sequence of keys with len > 0 in lexsort'

# === the Frobenius norm is of a matrix ===
assert np.linalg.norm(np.ones((2, 2)), ord='fro') == 2.0
assert np.linalg.norm(np.ones((2, 2, 2)), ord='fro', axis=(0, 2)).tolist() == [2.0, 2.0]
for vector, axis in [(np.array([3.0, 4.0]), None), (np.ones((2, 2)), 0)]:
    try:
        np.linalg.norm(vector, ord='fro', axis=axis)
        assert False, 'expected the Frobenius norm of a vector to fail'
    except ValueError as exc:
        assert str(exc) == "Invalid norm order 'fro' for vectors"

# === digitize with decreasing bins, on the edges ===
assert np.digitize([1, 5, 2.5, 2], [3, 2, 1]).tolist() == [2, 0, 1, 1]
assert np.digitize([1, 5, 2.5, 2], [3, 2, 1], right=True).tolist() == [3, 0, 1, 2]

# === histogram with no edges, and with a range too wide for its bins ===
assert [part.tolist() for part in np.histogram([1, 2, 3], bins=[])] == [[], []]
assert [part.tolist() for part in np.histogram([1, 2, 3], bins=[2])] == [[], [2]]
try:
    np.histogram([1e308, -1e308])
    assert False, 'expected an infinite range to fail'
except ValueError as exc:
    assert str(exc) == 'Too many bins for data range. Cannot create 10 finite-sized bins.'

# === the largest absolute value of no elements is zero ===
assert np.linalg.norm([], np.inf) == 0.0
assert np.linalg.norm(np.zeros((3, 0)), np.inf, axis=1).tolist() == [0.0, 0.0, 0.0]
assert np.linalg.norm(np.zeros((0, 3)), np.inf, axis=1).tolist() == []
try:
    np.linalg.norm([], -np.inf)
    assert False, 'expected the smallest absolute value of no elements to fail'
except ValueError as exc:
    assert str(exc) == 'zero-size array to reduction operation minimum which has no identity'

# === searchsorted with a side that is not a string ===
try:
    np.searchsorted([1, 2], 1, side=9.0)
    assert False, 'expected a float side to fail'
except TypeError as exc:
    assert str(exc) == 'search side must be str, not float'
