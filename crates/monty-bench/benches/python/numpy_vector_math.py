# Elementwise maths, masks and reductions on 100k-element arrays: the time is in the array kernels.
import numpy as np

n = 100_000
x = np.linspace(0.0, 10.0, n)
y = np.arange(n) % 7
checksum = 0.0
for _ in range(20):
    z = (x - x.mean()) / np.sqrt(((x - x.mean()) ** 2).mean())
    mask = (z > 0.5) & (y != 3)
    picked = z[mask]
    checksum += picked.sum() + (x * y).max() + np.dot(z, z) / n + np.exp(-x[::4]).sum()
assert abs(checksum - 731665.147866862) < 1e-6
