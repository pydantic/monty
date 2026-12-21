# Least-squares fit of a line to 50,000 (x, y) points, then the residual sum of squares.
# Both loops iterate two lists with `zip` and accumulate several float sums.


def fit(xs, ys):
    n = len(xs)
    sx = 0.0
    sy = 0.0
    sxx = 0.0
    sxy = 0.0
    for x, y in zip(xs, ys):
        sx += x
        sy += y
        sxx += x * x
        sxy += x * y
    slope = (n * sxy - sx * sy) / (n * sxx - sx * sx)
    intercept = (sy - slope * sx) / n
    residual = 0.0
    for x, y in zip(xs, ys):
        e = y - (slope * x + intercept)
        residual += e * e
    return slope, intercept, residual


xs = [i / 100.0 for i in range(50_000)]
ys = [3.0 * x + 2.0 + ((i * 17) % 11 - 5) / 10.0 for i, x in enumerate(xs)]
slope, intercept, residual = fit(xs, ys)
for _ in range(4):
    slope, intercept, residual = fit(xs, ys)
assert abs(slope - 3.0) < 1e-4
assert abs(intercept - 2.0) < 1e-2
assert abs(residual - 5000.0) < 1.0
