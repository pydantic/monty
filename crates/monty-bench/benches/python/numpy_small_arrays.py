# Many operations on 8-element arrays: the time is in dispatch, argument binding and allocation.
import numpy as np

weights = np.array([0.5, 1.5, -2.0, 0.25, 3.0, -1.0, 0.75, 2.0])
total = 0.0
for i in range(20_000):
    v = np.arange(8) * 0.5 + i
    w = v * weights + 1.0
    if w[3] > w[2]:
        total += w.sum()
    total += (w > 0).sum() + v[1:5].mean()
assert total == 1200482500.0
