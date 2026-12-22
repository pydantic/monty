# Column statistics on a table of readings: reductions along both axes, broadcasting the results
# back over the table, masks and `np.minimum` / `np.maximum` clipping.
import numpy as np

rows, cols = 2_000, 50
table = (np.arange(rows * cols) % 977 * 0.25 + np.arange(rows * cols) % 13).reshape(rows, cols)
checksum = 0.0
for _ in range(10):
    centred = table - table.mean(axis=0)
    spread = np.sqrt((centred * centred).mean(axis=0))
    scores = centred / spread
    clipped = np.minimum(np.maximum(scores, -1.5), 1.5)
    outliers = (np.abs(scores) > 1.5).sum(axis=1)
    span = table.max(axis=1) - table.min(axis=1)
    checksum += clipped.sum(axis=1).max() + outliers.sum() + span.mean() + table.sum(axis=0).min()
assert abs(checksum - 2_686_514.7694134) < 1e-3
