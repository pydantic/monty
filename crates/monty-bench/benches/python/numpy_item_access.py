# Element-by-element reads and writes and small window views, the loops generated code often writes
# where a vectorised call would do: the time is in indexing, not in the kernels.
import numpy as np

n = 20_000
values = np.arange(n) * 0.5
out = np.zeros(n)
for i in range(n):
    out[i] = values[i] * 2.0 + 1.0

window = 8
smooth = np.zeros(n - window)
for i in range(0, n - window, 4):
    smooth[i] = values[i : i + window].mean()

grid = np.zeros((100, 100))
for row in range(100):
    grid[row, row] = row
    grid[row, :3] = [1.0, 2.0, 3.0]
corner = 0.0
for row in grid:
    corner += row[0] + row[2]

assert out.sum() == 200_010_000.0
assert smooth.sum() == 24_983_752.5
assert grid.sum() == 5_547.0
assert corner == 400.0
