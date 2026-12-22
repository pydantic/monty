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
