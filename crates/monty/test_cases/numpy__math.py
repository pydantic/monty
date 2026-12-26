import numpy as np


def close(actual, expected):
    """Whether every element is within a few ulps: NumPy's SIMD loops differ from libm in the last bit."""
    actual, expected = np.asarray(actual), np.asarray(expected)
    return actual.shape == expected.shape and bool((np.abs(actual - expected) <= 1e-15 * (1 + np.abs(expected))).min())


# === trigonometric functions ===
x = np.array([0.0, 0.5, 1.0])
assert close(np.sin(x), [0.0, 0.479425538604203, 0.8414709848078965])
assert close(np.cos(x), [1.0, 0.8775825618903728, 0.5403023058681398])
assert close(np.tan(x), [0.0, 0.5463024898437905, 1.5574077246549023])
assert close(np.arcsin(x), [0.0, 0.5235987755982989, 1.5707963267948966])
assert close(np.arccos(x), [1.5707963267948966, 1.0471975511965979, 0.0])
assert close(np.arctan(x), [0.0, 0.4636476090008061, 0.7853981633974483])
assert close(np.sinh(x), [0.0, 0.5210953054937474, 1.1752011936438014])
assert close(np.cosh(x), [1.0, 1.1276259652063807, 1.5430806348152437])
assert close(np.tanh(x), [0.0, 0.46211715726000974, 0.7615941559557649])
assert np.sin(x).dtype == np.float64
assert close(np.sin(2 * np.pi * np.arange(4) / 4), [0.0, 1.0, 0.0, -1.0])

# === logarithms and exponentials ===
assert close(np.log2(np.array([1.0, 2.0, 10.0])), [0.0, 1.0, 3.321928094887362])
assert close(np.log10(np.array([1.0, 10.0, 2.0])), [0.0, 1.0, 0.3010299956639812])
assert close(np.log1p(x), [0.0, 0.4054651081081644, 0.6931471805599453])
assert close(np.expm1(x), [0.0, 0.6487212707001282, 1.718281828459045])

# === ints, lists and scalars are converted to float ===
assert close(np.sin(np.arange(3)), [0.0, 0.8414709848078965, 0.9092974268256817])
assert np.cos(np.arange(3)).dtype == np.float64
assert close(np.cos([0.0, 0.5]), [1.0, 0.8775825618903728])
assert abs(np.sin(0.5) - 0.479425538604203) < 1e-12
assert abs(np.log2(8) - 3.0) < 1e-12
assert close(np.sin(np.arange(6).reshape(2, 3)), np.sin(np.arange(6)).reshape(2, 3))

# === infinities ===
assert np.tanh(np.array([np.inf, -np.inf])).tolist() == [1.0, -1.0]

# === floor, ceil and trunc ===
r = np.array([-2.5, -0.5, 0.0, 0.5, 2.5])
assert np.floor(r).tolist() == [-3.0, -1.0, 0.0, 0.0, 2.0]
assert np.ceil(r).tolist() == [-2.0, -0.0, 0.0, 1.0, 3.0]
assert np.trunc(r).tolist() == [-2.0, -0.0, 0.0, 0.0, 2.0]
assert np.floor(r).dtype == np.float64
assert np.floor(2.5) == 2.0
assert np.ceil([0.1, 1.0]).tolist() == [1.0, 1.0]
# integers and bools are left as they are
ints = np.arange(3)
assert np.floor(ints).tolist() == [0, 1, 2]
assert np.floor(ints).dtype == np.int64
assert np.ceil(ints).dtype == np.int64
assert np.trunc(np.array([True, False])).dtype == np.bool_
floored = np.floor(ints)
floored[0] = 9
assert ints[0] == 0, 'floor of an int array is a copy'

# === minimum and maximum ===
assert np.minimum(r, 0.25).tolist() == [-2.5, -0.5, 0.0, 0.25, 0.25]
assert np.maximum(r, 0.25).tolist() == [0.25, 0.25, 0.25, 0.5, 2.5]
assert np.minimum(r, r[::-1]).tolist() == [-2.5, -0.5, 0.0, -0.5, -2.5]
assert np.minimum(1, np.minimum(r / 0.5, (2.5 - r) / 0.5)).tolist() == [-5.0, -1.0, 0.0, 1.0, 0.0]
assert np.minimum(np.arange(4), 2).tolist() == [0, 1, 2, 2]
assert np.minimum(np.arange(4), 2).dtype == np.int64
assert np.minimum(np.arange(4), 1.5).tolist() == [0.0, 1.0, 1.5, 1.5]
assert np.maximum([1, 5], [3, 2]).tolist() == [3, 5]
assert np.maximum(np.array([True, False]), np.array([False, False])).tolist() == [True, False]
assert np.minimum(np.array([True, False]), np.array([True, True])).tolist() == [True, False]
assert np.minimum(np.arange(3)[:, None], np.arange(4)).tolist() == [[0, 0, 0, 0], [0, 1, 1, 1], [0, 1, 2, 2]]
assert np.minimum(3, 2.5) == 2.5
assert np.maximum(3, 2) == 3
# nan wins from either side
low = np.minimum(np.array([1.0, np.nan, 3.0]), np.array([np.nan, 2.0, 1.0]))
assert low[0] != low[0], 'minimum propagates nan from the right'
assert low[1] != low[1], 'minimum propagates nan from the left'
assert low[2] == 1.0
high = np.maximum(np.array([1.0, np.nan, 3.0]), np.array([np.nan, 2.0, 1.0]))
assert high[0] != high[0], 'maximum propagates nan from the right'
assert high[1] != high[1], 'maximum propagates nan from the left'
assert high[2] == 3.0
try:
    np.minimum(np.arange(3), np.arange(4))
    assert False, 'expected a broadcast error'
except ValueError as exc:
    assert str(exc) == 'operands could not be broadcast together with shapes (3,) (4,) '

# === isnan, isinf and isfinite ===
f = np.array([3.5, -1.0, 0.0, float('nan'), float('inf'), float('-inf')])
k = np.array([3, -1, 0, 7])
assert np.isnan(f).tolist() == [False, False, False, True, False, False]
assert np.isinf(f).tolist() == [False, False, False, False, True, True]
assert np.isfinite(f).tolist() == [True, True, True, False, False, False]
assert np.isnan(f).dtype == np.bool_
assert np.isnan(k).tolist() == [False, False, False, False]
assert np.isinf(k).tolist() == [False, False, False, False]
assert np.isfinite(k).tolist() == [True, True, True, True]
assert np.isfinite(np.array([True, False])).tolist() == [True, True]
assert np.isnan(1.5) == False
assert np.isnan(float('nan')) == True
assert np.isinf([1.0, float('inf')]).tolist() == [False, True]
assert np.isfinite(f.reshape(2, 3).T).tolist() == [[True, False], [True, False], [True, False]]
assert repr(f[~np.isnan(f)]) == 'array([ 3.5, -1. ,  0. ,  inf, -inf])'

# === sign and square ===
assert repr(np.sign(f)) == 'array([ 1., -1.,  0., nan,  1., -1.])'
assert np.sign(k).tolist() == [1, -1, 0, 1]
assert str(np.sign(np.array([-0.0]))[0]) == '0.0'
assert np.sign(-2.5) == -1.0
assert np.square(k).tolist() == [9, 1, 0, 49]
assert np.square(f[:3]).tolist() == [12.25, 1.0, 0.0]
assert np.square(3) == 9
assert np.square(k).dtype == np.int64
try:
    np.sign(np.array([True]))
    assert False, 'expected sign of a bool array to fail'
except TypeError as exc:
    assert (
        str(exc)
        == "ufunc 'sign' did not contain a loop with signature matching types <class 'numpy.dtypes.BoolDType'> -> None"
    )

# === degrees and radians ===
assert np.deg2rad(np.array([0.0, 90.0, 180.0, -45.0])).tolist() == [
    0.0,
    1.5707963267948966,
    3.141592653589793,
    -0.7853981633974483,
]
assert np.radians(np.array([0.0, 90.0, 180.0, -45.0])).tolist() == [
    0.0,
    1.5707963267948966,
    3.141592653589793,
    -0.7853981633974483,
]
assert np.rad2deg(np.array([0.0, 1.0, -0.5])).tolist() == [0.0, 57.29577951308232, -28.64788975654116]
assert np.degrees(np.array([0.0, 1.0, -0.5])).tolist() == [0.0, 57.29577951308232, -28.64788975654116]
assert np.radians(180) == 3.141592653589793
assert np.degrees(np.pi) == 180.0
assert np.deg2rad(k).tolist() == [0.05235987755982989, -0.017453292519943295, 0.0, 0.12217304763960307]

# === the operators as functions ===
assert np.add(k, 1).tolist() == [4, 0, 1, 8]
assert repr(np.subtract(k, f[:4])) == 'array([-0.5,  0. ,  0. ,  nan])'
assert np.multiply(k, k).tolist() == [9, 1, 0, 49]
assert np.divide(k, 2).tolist() == [1.5, -0.5, 0.0, 3.5]
assert np.true_divide(k, 2).tolist() == [1.5, -0.5, 0.0, 3.5]
assert np.floor_divide(k, 2).tolist() == [1, -1, 0, 3]
assert np.mod(k, 3).tolist() == [0, 2, 0, 1]
assert np.remainder(k, 3).tolist() == [0, 2, 0, 1]
assert np.power(k, 2).tolist() == [9, 1, 0, 49]
assert np.add([1, 2], [0.5, 0.5]).tolist() == [1.5, 2.5]
assert np.add(1, 2) == 3
assert np.subtract(k, k).dtype == np.int64
assert np.divide(k, 2).dtype == np.float64
assert close(np.arctan2(np.array([1.0, -1.0, 0.0]), np.array([1.0, 1.0, -1.0])), [np.pi / 4, -np.pi / 4, np.pi])
assert abs(np.arctan2(0, -1) - np.pi) < 1e-15
assert np.arctan2(k, k).dtype == np.float64

# === logical functions ===
assert np.logical_not(k).tolist() == [False, False, True, False]
assert np.logical_not(f).tolist() == [False, False, True, False, False, False]
assert np.logical_not(np.array([True, False])).tolist() == [False, True]
assert np.logical_not(0) == True
assert np.logical_and(k, f[:4]).tolist() == [True, True, False, True]
assert np.logical_and(k > 0, k < 5).tolist() == [True, False, False, False]
assert np.logical_or(k, [0, 0, 0, 0]).tolist() == [True, True, False, True]
assert np.logical_or(0.0, 0) == False
assert np.logical_and(k, 2.5).dtype == np.bool_
assert np.logical_or(k.reshape(2, 2), [0, 1]).tolist() == [[True, True], [False, True]]

# === round ===
h = np.array([0.5, 1.5, 2.5, -0.5, -1.5, 1.2345, 2.675, 1234.5678])
assert np.round(h).tolist() == [0.0, 2.0, 2.0, -0.0, -2.0, 1.0, 3.0, 1235.0]
assert np.round(h, 2).tolist() == [0.5, 1.5, 2.5, -0.5, -1.5, 1.23, 2.68, 1234.57]
assert np.round(h, decimals=3).tolist() == [0.5, 1.5, 2.5, -0.5, -1.5, 1.234, 2.675, 1234.568]
assert np.around(h, 1).tolist() == [0.5, 1.5, 2.5, -0.5, -1.5, 1.2, 2.7, 1234.6]
assert np.round(h, -2).tolist() == [0.0, 0.0, 0.0, -0.0, -0.0, 0.0, 0.0, 1200.0]
assert h.round().tolist() == [0.0, 2.0, 2.0, -0.0, -2.0, 1.0, 3.0, 1235.0]
assert h.round(1).tolist() == [0.5, 1.5, 2.5, -0.5, -1.5, 1.2, 2.7, 1234.6]
assert h.round(decimals=2).tolist() == [0.5, 1.5, 2.5, -0.5, -1.5, 1.23, 2.68, 1234.57]
assert np.round(k).tolist() == [3, -1, 0, 7]
assert np.round(k).dtype == np.int64
assert np.round(2.5) == 2.0
assert np.round(3.14159, 3) == 3.142
assert np.round(h.reshape(2, 4).T, 1).tolist() == [[0.5, -1.5], [1.5, 1.2], [2.5, 2.7], [-0.5, 1234.6]]
assert str(np.round(np.array([-0.4]))[0]) == '-0.0'
try:
    np.round(h, 1.5)
    assert False, 'expected float decimals to fail'
except TypeError as exc:
    assert str(exc) == "'float' object cannot be interpreted as an integer"

# === where ===
assert np.where(k > 1, k, -k).tolist() == [3, 1, 0, 7]
assert np.where(k > 1, 1, 0).tolist() == [1, 0, 0, 1]
assert np.where(k > 1, 1.5, 0).tolist() == [1.5, 0.0, 0.0, 1.5]
assert np.where(k > 1, k, 0.5).tolist() == [3.0, 0.5, 0.5, 7.0]
assert np.where(k > 1, True, False).tolist() == [True, False, False, True]
assert np.where(k > 1, 1, 0).dtype == np.int64
assert np.where(k.reshape(2, 2) > 1, k.reshape(2, 2), [10, 20]).tolist() == [[3, 20], [10, 7]]
assert np.where([True, False], [[1, 2], [3, 4]], 0).tolist() == [[1, 0], [3, 0]]
assert np.where(True, 1, 2) == 1
assert repr(np.where(f > 0, f, 0.0)) == 'array([3.5, 0. , 0. , 0. , inf, 0. ])'
assert [axis.tolist() for axis in np.where(k > 1)] == [[0, 3]]
assert [axis.tolist() for axis in np.where(k.reshape(2, 2) > 1)] == [[0, 1], [0, 1]]
assert [axis.tolist() for axis in np.where([0, 3, 0, 4])] == [[1, 3]]
assert len(np.where(k > 100)[0]) == 0
try:
    np.where(k > 1, k)
    assert False, 'expected two arguments to fail'
except ValueError as exc:
    assert str(exc) == 'either both or neither of x and y should be given'
try:
    np.where(k > 1, k, [1, 2, 3])
    assert False, 'expected a broadcast error'
except ValueError as exc:
    assert str(exc) == 'operands could not be broadcast together with shapes (4,) (4,) (3,) '

# === clip ===
assert np.clip(k, 0, 5).tolist() == [3, 0, 0, 5]
assert np.clip(k, 0, 5).dtype == np.int64
assert np.clip(k, 0.5, 5).tolist() == [3.0, 0.5, 0.5, 5.0]
assert repr(np.clip(f, -1.0, 1.0)) == 'array([ 1., -1.,  0., nan,  1., -1.])'
assert np.clip(k, None, 1).tolist() == [1, -1, 0, 1]
assert np.clip(k, 1, None).tolist() == [3, 1, 1, 7]
assert k.clip(0, 5).tolist() == [3, 0, 0, 5]
assert k.clip(min=1).tolist() == [3, 1, 1, 7]
assert k.clip(max=1).tolist() == [1, -1, 0, 1]
assert f[:3].clip(0.0, 3.0).tolist() == [3.0, 0.0, 0.0]
assert np.clip(k, [0, 0, 1, 1], 4).tolist() == [3, 0, 1, 4]
assert np.clip(k.reshape(2, 2), 0, [1, 5]).tolist() == [[1, 0], [0, 5]]
assert np.clip(7, 0, 5) == 5
assert np.clip([1, 9], 2, 3).tolist() == [2, 3]
assert np.clip(k, None, None).tolist() == [3, -1, 0, 7]
assert k.clip().tolist() == [3, -1, 0, 7]

# === isclose, allclose and array_equal ===
assert np.isclose(f, f).tolist() == [True, True, True, False, True, True]
assert np.isclose(f, f, equal_nan=True).tolist() == [True, True, True, True, True, True]
assert np.isclose(1.0, 1.0 + 1e-10) == True
assert np.isclose(1.0, 1.1) == False
assert np.isclose(k, k + 1e-7, rtol=0, atol=1e-6).tolist() == [True, True, True, True]
assert np.isclose(k, k + 1e-5, rtol=0, atol=1e-6).tolist() == [False, False, False, False]
assert np.isclose([1e10, 1e-8], [1.00001e10, 1e-9]).tolist() == [True, True]
assert np.isclose(k.reshape(2, 2), [3, -1]).tolist() == [[True, True], [False, False]]
assert np.allclose(f[:3], f[:3] + 1e-9) == True
assert np.allclose(k, k + 1) == False
assert np.allclose(f, f) == False
assert np.allclose(f, f, equal_nan=True) == True
assert np.allclose(1.0, 1.1, atol=0.2) == True
assert np.allclose([100.0], [101.0], rtol=0.02) == True
assert np.allclose([], []) == True
assert np.allclose(k, k.astype(float)) == True
assert np.array_equal(k, k.copy()) == True
assert np.array_equal(k, k + 1) == False
assert np.array_equal(k, k.reshape(2, 2)) == False
assert np.array_equal([1, 2], [1, 2]) == True
assert np.array_equal(k, k * 1.0) == True
assert np.array_equal(f, f) == False
assert np.array_equal(3, 3) == True
try:
    np.allclose(k, [1, 2, 3])
    assert False, 'expected a broadcast error'
except ValueError as exc:
    assert str(exc) == 'operands could not be broadcast together with shapes (4,) (3,) '

# === array_equal of views, compared where they lie ===
ae = np.arange(12).reshape(3, 4)
assert np.array_equal(ae.T, ae.T.copy()) == True
assert np.array_equal(ae.T, ae.copy().T) == True
assert np.array_equal(ae[::-1, ::2], np.array([[8, 10], [4, 6], [0, 2]])) == True
assert np.array_equal(ae[::2], ae[::-2]) == False
assert np.array_equal(ae.T, ae.T.astype(float)) == True
assert np.array_equal(ae[:, 1] > 4, [False, True, True]) == True
assert np.array_equal(ae[:, 0], [0.0, 4.0, 8.5]) == False
assert np.array_equal(np.array([1.0, np.nan])[::-1], np.array([np.nan, 1.0])) == False
assert np.array_equal(np.array(3), np.array(3.0)) == True
assert np.array_equal(np.zeros((0, 3)).T, np.zeros((3, 0))) == True
assert np.array_equal(np.array([True, False])[::-1], [0, 1]) == True
