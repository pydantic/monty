# Moving data between Python lists and arrays: `np.array` on flat and nested lists, `tolist`,
# iteration and `sum` over an array from Python.
import numpy as np

flat = [i * 0.5 for i in range(50_000)]
nested = [[i + j for j in range(50)] for i in range(1_000)]
total = 0.0
for _ in range(5):
    a = np.array(flat)
    b = np.array(nested)
    back = a.tolist()
    rows = b.tolist()
    total += back[-1] + rows[-1][-1] + len(back) + len(rows)
    total += sum(x for x in a[:2_000]) + b[::100].sum()
    total += float(np.asarray(nested[0], dtype=float).mean()) + int(np.array([True, False, True]).sum())
assert total == 6_569_120.0
