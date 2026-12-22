import numpy as np


def close(actual, expected):
    """Whether every element is within a few ulps: NumPy's SIMD loops differ from libm in the last bit."""
    actual, expected = np.asarray(actual), np.asarray(expected)
    return actual.shape == expected.shape and bool((np.abs(actual - expected) <= 1e-12 * (1 + np.abs(expected))).min())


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
