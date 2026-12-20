# Estimates pi from 100,000 random points in the unit square.
# Every iteration calls `random.random()` twice, so this measures a stdlib call from a float loop.
import random


def estimate_pi(n):
    inside = 0
    for _ in range(n):
        x = random.random()
        y = random.random()
        if x * x + y * y < 1.0:
            inside += 1
    return 4.0 * inside / n


random.seed(12345)
assert abs(estimate_pi(100_000) - 3.14159) < 0.05
