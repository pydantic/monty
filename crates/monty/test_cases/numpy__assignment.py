import sys

import numpy as np

# === item assignment ===
a = np.arange(12).reshape(3, 4)
a[1, 2] = -1
a[2] = [7, 8, 9, 10]
a[0, 1:3] = 50
assert a.tolist() == [[0, 50, 50, 3], [4, 5, -1, 7], [7, 8, 9, 10]]
a[:, 0] = np.array([1, 2, 3])
a[-1, -1] = 0
assert a.tolist() == [[1, 50, 50, 3], [2, 5, -1, 7], [3, 8, 9, 0]]
a[...] = 0
assert a.sum() == 0
a[:] = [[1], [2], [3]]
assert a.tolist() == [[1, 1, 1, 1], [2, 2, 2, 2], [3, 3, 3, 3]]
a[::2, ::3] = [[5, 6]]
assert a.tolist() == [[5, 1, 1, 6], [2, 2, 2, 2], [5, 3, 3, 6]]

# === assignment converts to the array's dtype ===
i = np.arange(4)
i[0] = 7.9
i[1] = True
i[2:] = np.array([-1.5, 2.5])
assert i.tolist() == [7, 1, -1, 2]
assert i.dtype == np.int64
f = np.zeros(3)
f[0] = 2
f[1:] = np.array([True, False])
assert f.tolist() == [2.0, 1.0, 0.0]
b = np.array([True, False, True])
b[1] = 5
b[2] = 0.0
assert b.tolist() == [True, True, False]

# === boolean mask assignment ===
m = np.arange(6)
m[m > 3] = 0
assert m.tolist() == [0, 1, 2, 3, 0, 0]
m[m == 0] = np.array([7, 8, 9])
assert m.tolist() == [7, 1, 2, 3, 8, 9]
m[m < 3] = [10, 20]
assert m.tolist() == [7, 10, 20, 3, 8, 9]
g = np.arange(6).reshape(2, 3) * 1.0
g[g > 2] = -1.0
assert g.tolist() == [[0.0, 1.0, 2.0], [-1.0, -1.0, -1.0]]
flags = np.array([True, False, True])
flags[flags] = False
assert flags.tolist() == [False, False, False]

# === a slice is a view: writes go both ways ===
base = np.arange(12).reshape(3, 4)
row = base[0]
row += 10
assert base[0].tolist() == [10, 11, 12, 13]
base[0, 0] = -1
assert row[0] == -1
col = base[:, 1]
col[:] = 0
assert base.tolist() == [[-1, 0, 12, 13], [4, 0, 6, 7], [8, 0, 10, 11]]
inner = base[1:, 2:][0]
inner[1] = 99
assert base[1, 3] == 99
rev = base[::-1, ::-1]
rev[0, 0] = 77
assert base[2, 3] == 77
base *= 2
assert row.tolist() == [-2, 0, 24, 26]
assert col.tolist() == [0, 0, 0]

# === in-place operators on views ===
z = np.zeros((2, 3))
z[:, 0] += 1
z[1] *= 0
z[0, 1:] -= 2.5
assert z.tolist() == [[1.0, -2.5, -2.5], [0.0, 0.0, 0.0]]
rows = [r for r in z]
rows[1] += 7
assert z[1].tolist() == [7.0, 7.0, 7.0]
z[0] /= 2
z[0] **= 2
assert z[0].tolist() == [0.25, 1.5625, 1.5625]

# === .T and reshape share the elements ===
r = np.arange(6).reshape(2, 3)
t = r.T
t[0, 1] = 30
assert r[1, 0] == 30
flat = r.reshape(6)
flat[5] = 50
assert r[1, 2] == 50
tr = r.T.reshape(6)
tr[0] = -9
assert r[0, 0] == 0, 'reshaping a transposed array copies'

# === copies do not share ===
src = np.arange(4)
dup = src.copy()
dup[0] = 100
cast = src.astype(float)
cast[1] = 100.0
picked = src[src >= 0]
picked[2] = 100
total = src + 0
total[3] = 100
assert src.tolist() == [0, 1, 2, 3]

# === overlapping assignment reads the old values ===
o = np.arange(6)
o[1:] = o[:-1]
assert o.tolist() == [0, 0, 1, 2, 3, 4]
o[:-1] = o[1:]
assert o.tolist() == [0, 1, 2, 3, 4, 4]
o[::-1] = o
assert o.tolist() == [4, 4, 3, 2, 1, 0]
o[:3] += o[3:]
assert o.tolist() == [6, 5, 3, 2, 1, 0]


# === a view keeps its elements alive ===
def tail():
    local = np.arange(5) * 2
    return local[3:]


kept = tail()
assert kept.tolist() == [6, 8]
kept[0] = 1
assert kept.tolist() == [1, 8]

# === in-place operators update the elements where they are ===
p = np.arange(6) * 1.0
alias = p
p += 1
p *= np.arange(6)
p -= [1, 1, 1, 1, 1, 1]
p /= 2
assert alias.tolist() == [-0.5, 0.5, 2.5, 5.5, 9.5, 14.5]
p //= 2
p %= 3
assert alias.tolist() == [2.0, 0.0, 1.0, 2.0, 1.0, 1.0]
p += p[::-1]
assert alias.tolist() == [3.0, 1.0, 3.0, 3.0, 1.0, 3.0]
p[::2] += p[1::2]
assert alias.tolist() == [4.0, 1.0, 6.0, 3.0, 4.0, 3.0]
p **= 2
assert alias.tolist() == [16.0, 1.0, 36.0, 9.0, 16.0, 9.0]
q = np.arange(6)
q += True
q *= 3
q -= np.arange(6)[::-1]
q //= 2
q %= 4
q |= 8
q &= 13
q ^= np.arange(6)
assert q.tolist() == [9, 8, 11, 10, 13, 12]
assert q.dtype == np.int64
grid2 = np.zeros((2, 3))
grid2 += np.array([1.0, 2.0, 3.0])
grid2 *= np.array([[2.0], [3.0]])
grid2[:, ::2] -= 1
grid2.T[1] += np.arange(2)
assert grid2.tolist() == [[1.0, 4.0, 5.0], [2.0, 7.0, 8.0]]
try:
    q += 0.5
    assert False, 'expected a casting error'
except TypeError as exc:
    assert str(exc) == (
        "Cannot cast ufunc 'add' output from dtype('float64') to dtype('int64') with casting rule 'same_kind'"
    )
try:
    q /= 2
    assert False, 'expected a casting error'
except TypeError as exc:
    assert str(exc) == (
        "Cannot cast ufunc 'divide' output from dtype('float64') to dtype('int64') with casting rule 'same_kind'"
    )
try:
    p += np.zeros((2, 6))
    assert False, 'expected a shape error'
except ValueError as exc:
    assert str(exc) == "non-broadcastable output operand with shape (6,) doesn't match the broadcast shape (2,6)"
assert q.tolist() == [9, 8, 11, 10, 13, 12]
assert alias.tolist() == [16.0, 1.0, 36.0, 9.0, 16.0, 9.0]

# === masked assignment into contiguous and strided targets ===
w = np.arange(20) * 1.0
w[w % 3 == 0] = -1.0
assert w.tolist() == [
    -1.0,
    1.0,
    2.0,
    -1.0,
    4.0,
    5.0,
    -1.0,
    7.0,
    8.0,
    -1.0,
    10.0,
    11.0,
    -1.0,
    13.0,
    14.0,
    -1.0,
    16.0,
    17.0,
    -1.0,
    19.0,
]
w[w < 0] = np.arange(7) * 100.0
assert w[::3].tolist() == [0.0, 100.0, 200.0, 300.0, 400.0, 500.0, 600.0]
evens = w[::2]
evens[evens > 250] = 0.0
assert w.tolist() == [
    0.0,
    1.0,
    2.0,
    100.0,
    4.0,
    5.0,
    200.0,
    7.0,
    8.0,
    300.0,
    10.0,
    11.0,
    0.0,
    13.0,
    14.0,
    500.0,
    16.0,
    17.0,
    0.0,
    19.0,
]
evens[evens == 0] = [9.0, 8.0, 7.0]
assert w[::6].tolist() == [9.0, 200.0, 8.0, 7.0]

# === errors ===
e = np.arange(12).reshape(3, 4)
try:
    e[0] = [1, 2, 3]
    assert False, 'expected a broadcast error'
except ValueError as exc:
    assert str(exc) == 'could not broadcast input array from shape (3,) into shape (4,)'
try:
    e[:, 0] = np.zeros((3, 2))
    assert False, 'expected a broadcast error'
except ValueError as exc:
    assert str(exc) == 'could not broadcast input array from shape (3,2) into shape (3,)'
try:
    e[e == 0] = np.array([1, 2])
    assert False, 'expected a mask count error'
except ValueError as exc:
    assert str(exc) == (
        'NumPy boolean array indexing assignment cannot assign 2 input values '
        'to the 1 output values where the mask is true'
    )
try:
    e[5] = 1
    assert False, 'expected an index error'
except IndexError as exc:
    assert str(exc) == 'index 5 is out of bounds for axis 0 with size 3'
try:
    e[np.array([True, False])] = 1
    assert False, 'expected a mask shape error'
except IndexError as exc:
    assert str(exc) == (
        'boolean index did not match indexed array along axis 0; '
        'size of axis is 3 but size of corresponding boolean axis is 2'
    )
try:
    e[0, 0] = 2**70
    assert False, 'expected an overflow error'
except OverflowError as exc:
    if sys.platform == 'win32':
        # NumPy's wording on Windows, where a C long is 32 bits
        assert str(exc) == 'int too big to convert'
    else:
        assert str(exc) == 'Python int too large to convert to C long'
assert e.tolist() == [[0, 1, 2, 3], [4, 5, 6, 7], [8, 9, 10, 11]]

# === assigning through an integer array or a list ===
v = np.array([10.0, 20.0, 30.0, 40.0, 50.0])
grid = np.arange(12).reshape(3, 4)
b = v.copy()
b[[0, 1]] = 0.0
assert b.tolist() == [0.0, 0.0, 30.0, 40.0, 50.0]
b = v.copy()
b[[0, 1]] = [7.0, 8.0]
assert b.tolist() == [7.0, 8.0, 30.0, 40.0, 50.0]
b = v.copy()
b[np.array([0, 0, 1])] = np.array([1.0, 2.0, 3.0])
# a repeated index keeps the last value
assert b.tolist() == [2.0, 3.0, 30.0, 40.0, 50.0]
c = grid.copy()
c[[0, 2]] = 0
assert c.tolist() == [[0, 0, 0, 0], [4, 5, 6, 7], [0, 0, 0, 0]]
c = grid.copy()
c[[0, 2]] = [1, 2, 3, 4]
assert c.tolist() == [[1, 2, 3, 4], [4, 5, 6, 7], [1, 2, 3, 4]]
c = grid.copy()
c[[0, 2]] = [[1, 2, 3, 4], [5, 6, 7, 8]]
assert c.tolist() == [[1, 2, 3, 4], [4, 5, 6, 7], [5, 6, 7, 8]]
c = grid.copy()
c[[2, 0]] = c[[0, 2]]
assert c.tolist() == [[8, 9, 10, 11], [4, 5, 6, 7], [0, 1, 2, 3]]
c = grid.copy()
c[[1]] += 100
assert c.tolist() == [[0, 1, 2, 3], [104, 105, 106, 107], [8, 9, 10, 11]]
b = v.copy()
b[[0, 2]] += 1
assert b.tolist() == [11.0, 20.0, 31.0, 40.0, 50.0]
b = v.copy()
rows = np.array([1, 3])
b[rows] = b[rows] * 2
assert b.tolist() == [10.0, 40.0, 30.0, 80.0, 50.0]
b = v.copy()
b[[-1]] = 2.5
assert b.tolist() == [10.0, 20.0, 30.0, 40.0, 2.5]
d = np.arange(5)
d[d] = d[::-1].copy()
assert d.tolist() == [4, 3, 2, 1, 0]
d = np.arange(5)
d[[0, 1]] = 9.7
assert d.tolist() == [9, 9, 2, 3, 4]
e = grid.copy()
e.T[[0, 3]] = -1
assert e.tolist() == [[-1, 1, 2, -1], [-1, 5, 6, -1], [-1, 9, 10, -1]]
e = grid.copy()
e[[]] = 5
assert e.tolist() == [[0, 1, 2, 3], [4, 5, 6, 7], [8, 9, 10, 11]]
e = grid.copy()
e[[True, False, True]] = 0
assert e.tolist() == [[0, 0, 0, 0], [4, 5, 6, 7], [0, 0, 0, 0]]
e = grid.copy()
e[e[:, 0] > 3] = [1, 2, 3, 4]
assert e.tolist() == [[0, 1, 2, 3], [1, 2, 3, 4], [1, 2, 3, 4]]
e = grid.copy()
e[e[:, 0] > 3] *= -1
assert e.tolist() == [[0, 1, 2, 3], [-4, -5, -6, -7], [-8, -9, -10, -11]]
e = grid.copy()
e[np.array([False, True, True])] = [[1, 1, 1, 1], [2, 2, 2, 2]]
assert e.tolist() == [[0, 1, 2, 3], [1, 1, 1, 1], [2, 2, 2, 2]]
try:
    b[[0, 1]] = [1.0, 2.0, 3.0]
    assert False, 'expected a shape mismatch'
except ValueError as exc:
    assert (
        str(exc) == 'shape mismatch: value array of shape (3,) could not be broadcast to indexing result of shape (2,)'
    )
try:
    b[[9]] = 1.0
    assert False, 'expected an index error'
except IndexError as exc:
    assert str(exc) == 'index 9 is out of bounds for axis 0 with size 5'
try:
    b[np.array([0.5])] = 1.0
    assert False, 'expected a float index to fail'
except IndexError as exc:
    assert str(exc) == 'arrays used as indices must be of integer (or boolean) type'

# === a value with leading axes of length one broadcasts to the selection ===
b = v.copy()
b[[0, 1]] = np.array([[7.0, 8.0]])
assert b.tolist() == [7.0, 8.0, 30.0, 40.0, 50.0]
c = grid.copy()
c[[0, 2]] = np.array([[[1, 2, 3, 4]]])
assert c.tolist() == [[1, 2, 3, 4], [4, 5, 6, 7], [1, 2, 3, 4]]
try:
    b[[0, 1]] = np.array([[7.0], [8.0]])
    assert False, 'expected a shape mismatch'
except ValueError as exc:
    assert (
        str(exc) == 'shape mismatch: value array of shape (2,1) could not be broadcast to indexing result of shape (2,)'
    )

# === a scalar through an index array is cast to the array's dtype ===
d = np.arange(5)
d[[0, -1]] = 2.7
assert d.tolist() == [2, 1, 2, 3, 2]
d[np.array([3])] = True
assert d.tolist() == [2, 1, 2, 1, 2]
e = np.zeros(3, dtype=bool)
e[[1]] = 5
assert e.tolist() == [False, True, False]
f = v.copy()
f[::-1][[0, 1]] = 0.0
assert f.tolist() == [10.0, 20.0, 30.0, 0.0, 0.0]
f[[1, 1, 0]] = 7
assert f.tolist() == [7.0, 7.0, 30.0, 0.0, 0.0]
try:
    f[[9]] = 1.0
    assert False, 'expected an index out of bounds to fail'
except IndexError as exc:
    assert str(exc) == 'index 9 is out of bounds for axis 0 with size 5'

# === assigning through index arrays inside a tuple ===
ph = np.zeros((3, 4), dtype=int)
ph[np.arange(3), [1, 3, 0]] = 1
assert ph.tolist() == [[0, 1, 0, 0], [0, 0, 0, 1], [1, 0, 0, 0]]
ph[:, [0, 2]] = 7
assert ph.tolist() == [[7, 1, 7, 0], [7, 0, 7, 1], [7, 0, 7, 0]]
ph[[0, 2], 1] = [8, 9]
assert ph.tolist() == [[7, 8, 7, 0], [7, 0, 7, 1], [7, 9, 7, 0]]
ph[1, [0, 3]] = [5, 6]
assert ph[1].tolist() == [5, 0, 7, 6]
ph[[0, 1], [1, 2]] += 10
assert ph.tolist() == [[7, 18, 7, 0], [5, 0, 17, 6], [7, 9, 7, 0]]
ph[[2, 0], 1:3] = [[1, 2], [3, 4]]
assert ph.tolist() == [[7, 3, 4, 0], [5, 0, 17, 6], [7, 1, 2, 0]]
ph[np.array([True, False, True]), 3] = -1
assert ph[:, 3].tolist() == [-1, 6, -1]
ph[:, [1, 3]] = np.array([[1, 2], [3, 4], [5, 6]])
assert ph.tolist() == [[7, 1, 4, 2], [5, 3, 17, 4], [7, 5, 2, 6]]
ph[:, [0, 1]] *= 2
assert ph[:, :2].tolist() == [[14, 2], [10, 6], [14, 10]]
ph.T[[0, 1], [0, 1]] = 99
assert ph[0, 0] == 99
assert ph[1, 1] == 99
ph[[0, 0], [2, 2]] = [1, 2]
assert ph[0, 2] == 2
pq = np.array([[1, 0], [0, 1]])
pq[pq[0], pq[1]] = 5
assert pq.tolist() == [[1, 5], [5, 1]]
pr = np.zeros((2, 3, 2))
pr[:, [0, 2], 1] = 1.5
assert pr.tolist() == [[[0.0, 1.5], [0.0, 0.0], [0.0, 1.5]], [[0.0, 1.5], [0.0, 0.0], [0.0, 1.5]]]
pr[[0, 1], [1, 1]] = [[1.0, 2.0], [3.0, 4.0]]
assert pr[:, 1].tolist() == [[1.0, 2.0], [3.0, 4.0]]
try:
    ph[[0, 1], [0, 1]] = [1, 2, 3]
    assert False, 'expected a value of the wrong length to fail'
except ValueError as exc:
    assert (
        str(exc) == 'shape mismatch: value array of shape (3,) could not be broadcast to indexing result of shape (2,)'
    )
try:
    ph[[0, 5], [0, 1]] = 1
    assert False, 'expected an index out of bounds to fail'
except IndexError as exc:
    assert str(exc) == 'index 5 is out of bounds for axis 0 with size 3'

# === a float with no integer value into an int array ===
ia = np.arange(3)
for bad, error, message in [
    (np.nan, ValueError, 'cannot convert float NaN to integer'),
    (np.inf, OverflowError, 'cannot convert float infinity to integer'),
    (-np.inf, OverflowError, 'cannot convert float infinity to integer'),
    (
        1e300,
        OverflowError,
        'int too big to convert' if sys.platform == 'win32' else 'Python int too large to convert to C long',
    ),
]:
    for store in [
        'ia[0] = bad',
        'ia[:] = bad',
        'ia[[0, 1]] = bad',
        'ia[ia > 0] = bad',
        'ia[1:][0] = bad',
        'ia.fill(bad)',
    ]:
        try:
            exec(store)
            assert False, 'expected the store to fail'
        except error as exc:
            assert str(exc) == message
assert ia.tolist() == [0, 1, 2]
ia[1] = 2.9
assert ia.tolist() == [0, 2, 2]
ib = np.array([1.0, 2.0])
ib[0] = np.nan
ib[1] = np.inf
assert str(ib.tolist()) == '[nan, inf]'
ic = np.array([True, False])
ic[1] = np.nan
assert ic.tolist() == [True, True]

# === a value with leading axes of length one through index arrays ===
ls = np.zeros((2, 2))
ls[[0, 1], [0, 1]] = np.array([[5.0, 6.0]])
assert ls.tolist() == [[5.0, 0.0], [0.0, 6.0]]
ls[:, [1, 0]] = np.array([[[1.0, 2.0], [3.0, 4.0]]])
assert ls.tolist() == [[2.0, 1.0], [4.0, 3.0]]
try:
    ls[[0, 1], [0, 1]] = np.ones((2, 1, 2))
    assert False, 'expected a shape mismatch'
except ValueError as exc:
    assert (
        str(exc)
        == 'shape mismatch: value array of shape (2,1,2) could not be broadcast to indexing result of shape (2,)'
    )

# === a list of floats stored into an int array is checked element by element ===
si = np.zeros(3, dtype=int)
for store, error, message in [
    ('si[:2] = [np.inf, 2]', OverflowError, 'cannot convert float infinity to integer'),
    ('si[[0, 1]] = [2, -np.inf]', OverflowError, 'cannot convert float infinity to integer'),
    ('si[:2] = (np.nan, 2)', ValueError, 'cannot convert float NaN to integer'),
    ('si[si == 0] = [1, 2, np.nan]', ValueError, 'cannot convert float NaN to integer'),
]:
    try:
        exec(store)
        assert False, 'expected the store to fail'
    except error as exc:
        assert str(exc) == message
assert si.tolist() == [0, 0, 0]
sg = np.zeros((2, 2), dtype=int)
try:
    sg[:] = [[1.5, 2], (3, np.nan)]
    assert False, 'expected a nested nan to fail'
except ValueError as exc:
    assert str(exc) == 'cannot convert float NaN to integer'
si[:2] = [1.9, -2.9]
assert si.tolist() == [1, -2, 0]
sb = np.zeros(2, dtype=bool)
sb[:] = [np.nan, 0.0]
assert sb.tolist() == [True, False]

# === a list and an array: the array's operator wins, in place too ===
rows = [1, 2]
alias = rows
rows += np.array([3, 4])
assert rows.tolist() == [4, 6]
assert alias == [1, 2]
rows = [1, 2]
rows *= np.array([3, 4])
assert rows.tolist() == [3, 8]
