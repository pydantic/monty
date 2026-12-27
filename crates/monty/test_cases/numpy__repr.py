import numpy as np

# === integers ===
assert repr(np.array([1, -20, 300])) == 'array([  1, -20, 300])'
assert str(np.array([1, -20, 300])) == '[  1 -20 300]'
assert repr(np.array([[1, 22], [333, 4]])) == 'array([[  1,  22],\n       [333,   4]])'
assert str(np.array([[1, 22], [333, 4]])) == '[[  1  22]\n [333   4]]'
assert repr(np.array([-9223372036854775808])) == 'array([-9223372036854775808])'

# === booleans ===
assert repr(np.array([True, True])) == 'array([ True,  True])'
assert str(np.array([True, False])) == '[ True False]'
assert repr(np.array(True)) == 'array(True)'
assert str(np.array(True)) == 'True'

# === floats ===
assert repr(np.array([1.0, 2.0])) == 'array([1., 2.])'
assert str(np.array([1.0, 2.0])) == '[1. 2.]'
assert repr(np.array([0.5, 10.25, -3.0])) == 'array([ 0.5 , 10.25, -3.  ])'
assert repr(np.array([1 / 3, 2 / 3])) == 'array([0.33333333, 0.66666667])'
assert repr(np.array([1.123456789])) == 'array([1.12345679])'
assert repr(np.array([0.125, 0.375]) / 1e7) == 'array([1.25e-08, 3.75e-08])'
assert repr(np.array([0.1 + 0.2])) == 'array([0.3])'
assert repr(np.array([-0.0, 0.0])) == 'array([-0.,  0.])'
assert repr(np.array([100000.5, 2.0])) == 'array([1.000005e+05, 2.000000e+00])'
assert repr(np.array([12345678.0])) == 'array([12345678.])'
assert repr(np.array([123456789.0])) == 'array([1.23456789e+08])'
assert repr(np.array([1e16])) == 'array([1.e+16])'
assert repr(np.array([1e-5])) == 'array([1.e-05])'
assert repr(np.array([0.0001, 0.001])) == 'array([0.0001, 0.001 ])'
assert repr(np.array([0.00001, 1.0])) == 'array([1.e-05, 1.e+00])'
assert repr(np.array([1.0, 1000.0])) == 'array([   1., 1000.])'
assert repr(np.array([1.0, 1001.0])) == 'array([1.000e+00, 1.001e+03])'
assert repr(np.array([0.5, 1000.0])) == 'array([5.e-01, 1.e+03])'
assert repr(np.array([1e10, 1.5])) == 'array([1.0e+10, 1.5e+00])'
assert repr(np.array([1e100, 1e-100])) == 'array([1.e+100, 1.e-100])'
assert repr(np.array([1.5e300, -2.5e-300])) == 'array([ 1.5e+300, -2.5e-300])'
assert repr(np.array([0.0])) == 'array([0.])'
assert repr(np.array([1.5, 0.0])) == 'array([1.5, 0. ])'

# === nan and inf ===
assert repr(np.array([np.nan, 1.0, np.inf])) == 'array([nan,  1., inf])'
assert repr(np.array([np.nan, 1.5, -np.inf])) == 'array([ nan,  1.5, -inf])'
assert repr(np.array([np.nan])) == 'array([nan])'
assert repr(np.array([np.inf, -np.inf])) == 'array([ inf, -inf])'
assert repr(np.array([np.nan, 1e10])) == 'array([   nan, 1.e+10])'
assert str(np.array([np.nan, 0.25])) == '[ nan 0.25]'

# === 0-d arrays ===
assert repr(np.array(5)) == 'array(5)'
assert str(np.array(5)) == '5'
assert repr(np.array(1.0)) == 'array(1.)'
assert str(np.array(1.5)) == '1.5'
assert repr(np.array(-2.5)) == 'array(-2.5)'

# === empty arrays ===
assert repr(np.zeros(0)) == 'array([], dtype=float64)'
assert str(np.zeros(0)) == '[]'
assert repr(np.zeros((0, 2))) == 'array([], shape=(0, 2), dtype=float64)'
assert str(np.zeros((0, 2))) == '[]'
assert repr(np.zeros((2, 0), dtype=int)) == 'array([], shape=(2, 0), dtype=int64)'
assert repr(np.zeros(0, dtype=bool)) == 'array([], dtype=bool)'

# === line wrapping ===
assert repr(np.arange(30)) == (
    'array([ 0,  1,  2,  3,  4,  5,  6,  7,  8,  9, 10, 11, 12, 13, 14, 15, 16,\n'
    '       17, 18, 19, 20, 21, 22, 23, 24, 25, 26, 27, 28, 29])'
)
assert str(np.arange(30)) == (
    '[ 0  1  2  3  4  5  6  7  8  9 10 11 12 13 14 15 16 17 18 19 20 21 22 23\n 24 25 26 27 28 29]'
)
assert repr(np.arange(30) * 1.1) == (
    'array([ 0. ,  1.1,  2.2,  3.3,  4.4,  5.5,  6.6,  7.7,  8.8,  9.9, 11. ,\n'
    '       12.1, 13.2, 14.3, 15.4, 16.5, 17.6, 18.7, 19.8, 20.9, 22. , 23.1,\n'
    '       24.2, 25.3, 26.4, 27.5, 28.6, 29.7, 30.8, 31.9])'
)
assert repr(np.linspace(0, 1, 7)) == (
    'array([0.        , 0.16666667, 0.33333333, 0.5       , 0.66666667,\n       0.83333333, 1.        ])'
)
assert repr(np.arange(40).reshape(2, 20)) == (
    'array([[ 0,  1,  2,  3,  4,  5,  6,  7,  8,  9, 10, 11, 12, 13, 14, 15,\n'
    '        16, 17, 18, 19],\n'
    '       [20, 21, 22, 23, 24, 25, 26, 27, 28, 29, 30, 31, 32, 33, 34, 35,\n'
    '        36, 37, 38, 39]])'
)
assert str(np.arange(40).reshape(2, 20)) == (
    '[[ 0  1  2  3  4  5  6  7  8  9 10 11 12 13 14 15 16 17 18 19]\n'
    ' [20 21 22 23 24 25 26 27 28 29 30 31 32 33 34 35 36 37 38 39]]'
)
assert repr(np.array([True] * 20)) == (
    'array([ True,  True,  True,  True,  True,  True,  True,  True,  True,\n'
    '        True,  True,  True,  True,  True,  True,  True,  True,  True,\n'
    '        True,  True])'
)

# === three dimensions ===
assert repr(np.arange(8).reshape(2, 2, 2)) == (
    'array([[[0, 1],\n        [2, 3]],\n\n       [[4, 5],\n        [6, 7]]])'
)
assert str(np.arange(8).reshape(2, 2, 2)) == '[[[0 1]\n  [2 3]]\n\n [[4 5]\n  [6 7]]]'
assert repr(np.zeros((1, 1, 1))) == 'array([[[0.]]])'
assert repr(np.arange(4).reshape(1, 4, 1)) == 'array([[[0],\n        [1],\n        [2],\n        [3]]])'

# === summarised arrays ===
assert repr(np.arange(1000)) != repr(np.arange(1001))
assert repr(np.arange(1001)) == 'array([   0,    1,    2, ...,  998,  999, 1000], shape=(1001,))'
assert str(np.arange(1001)) == '[   0    1    2 ...  998  999 1000]'
assert (
    repr(np.arange(2000) * 0.5)
    == 'array([0.000e+00, 5.000e-01, 1.000e+00, ..., 9.985e+02, 9.990e+02,\n       9.995e+02], shape=(2000,))'
)
assert repr(np.arange(2000).reshape(2, 1000)) == (
    'array([[   0,    1,    2, ...,  997,  998,  999],\n'
    '       [1000, 1001, 1002, ..., 1997, 1998, 1999]], shape=(2, 1000))'
)
assert repr(np.arange(2000).reshape(1000, 2)) == (
    'array([[   0,    1],\n'
    '       [   2,    3],\n'
    '       [   4,    5],\n'
    '       ...,\n'
    '       [1994, 1995],\n'
    '       [1996, 1997],\n'
    '       [1998, 1999]], shape=(1000, 2))'
)
assert str(np.arange(2000).reshape(1000, 2)) == (
    '[[   0    1]\n [   2    3]\n [   4    5]\n ...\n [1994 1995]\n [1996 1997]\n [1998 1999]]'
)
assert repr(np.arange(1200).reshape(2, 3, 200)) == (
    'array([[[   0,    1,    2, ...,  197,  198,  199],\n'
    '        [ 200,  201,  202, ...,  397,  398,  399],\n'
    '        [ 400,  401,  402, ...,  597,  598,  599]],\n'
    '\n'
    '       [[ 600,  601,  602, ...,  797,  798,  799],\n'
    '        [ 800,  801,  802, ...,  997,  998,  999],\n'
    '        [1000, 1001, 1002, ..., 1197, 1198, 1199]]], shape=(2, 3, 200))'
)
assert repr(np.zeros(1001, dtype=bool)) == 'array([False, False, False, ..., False, False, False], shape=(1001,))'
assert repr(np.arange(1001) > 500) == 'array([False, False, False, ...,  True,  True,  True], shape=(1001,))'

# === printing inside containers and f-strings ===
assert str([np.array([1, 2])]) == '[array([1, 2])]'
assert f'{np.array([1.5, 2.5])}' == '[1.5 2.5]'
assert f'{np.array([1, 2])!r}' == 'array([1, 2])'
assert '%s' % np.array([1, 2]) == '[1 2]'

# === a format spec applies to a 0-d array's element, and to no other array ===
assert f'{np.array(1.5):.1f}' == '1.5'
assert f'{np.array(3):5d}' == '    3'
assert '{:.2f}'.format(np.array(2.0)) == '2.00'
assert f'{np.array([1, 2]):}' == '[1 2]'
for render in (
    lambda: f'{np.array([0.0]):<6}',
    lambda: format(np.array([1, 2]), '>9'),
    lambda: '{:>9}'.format(np.zeros((1, 1))),
):
    try:
        render()
        assert False, 'expected a format spec on an array to fail'
    except TypeError as exc:
        assert str(exc) == 'unsupported format string passed to numpy.ndarray.__format__'
