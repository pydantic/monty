# Summary statistics over a list of floats: mean, variance, min and max in two passes.
# The loops read list items and do float arithmetic and comparisons, with nothing written back.


def summarise(values):
    n = len(values)
    total = 0.0
    lo = values[0]
    hi = values[0]
    for v in values:
        total += v
        if v < lo:
            lo = v
        elif v > hi:
            hi = v
    mean = total / n
    squares = 0.0
    for v in values:
        d = v - mean
        squares += d * d
    return mean, squares / (n - 1), lo, hi


values = [((i * 7919) % 10_007) / 100.0 for i in range(50_000)]
mean, variance, lo, hi = summarise(values)
for _ in range(9):
    mean, variance, lo, hi = summarise(values)
assert abs(mean - 50.032094) < 1e-6
assert abs(variance - 834.526366) < 1e-5
assert (lo, hi) == (0.0, 100.06)
