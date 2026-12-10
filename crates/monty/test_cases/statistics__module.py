import statistics
from decimal import Decimal
from fractions import Fraction
from statistics import NormalDist, StatisticsError

# === Exact inputs and results ===
data = [Fraction(1, 3), Fraction(1, 2)]
assert statistics.mean(data) == Fraction(5, 12)
assert statistics.median(data) == Fraction(5, 12)
assert statistics.pvariance(data) == Fraction(1, 144)
assert statistics.quantiles(data, n=2) == [Fraction(5, 12)]
assert statistics.mode([0.5, Fraction(1, 2), Fraction(1, 3)]) == 0.5
assert statistics.harmonic_mean([Fraction(1, 3)]) == Fraction(1, 3)
assert statistics.mean([Decimal('1.1'), Decimal('1.2')]) == Decimal('1.15')
assert statistics.variance([Decimal('1.1'), Decimal('1.3')]) == Decimal('0.02')
assert statistics.pstdev([Decimal('1.1'), Decimal('1.3')]) == Decimal('0.1')

# === Distributions, correlation and regression ===
assert statistics.geometric_mean([1, 16]) == 4.0
assert statistics.harmonic_mean([40, 60]) == 48.0
assert statistics.median_grouped([1, 2, 2, 3]) == 2.0
assert statistics.correlation([1, 2, 3], [1, 3, 5], method='ranked') == 1.0
assert statistics.linear_regression([1, 2, 3], [1, 3, 5]) == (2.0, -1.0)
assert statistics.covariance([1, 2, 3], [1, 3, 5]) == 2.0
normal = NormalDist.from_samples([1, 2, 3])
assert (normal.mean, normal.stdev) == (2.0, 1.0)
assert abs(normal.inv_cdf(0.75) - 2.6744897501960817) < 1e-14
assert statistics.kde([0, 10], 1, 'uniform')(0) == 0.25
assert statistics.kde([0, 10], 1, 'uniform', cumulative=True)(0) == 0.25
rand = statistics.kde_random([0, 10], 1, 'uniform', seed=1)
assert rand() == statistics.kde_random([0, 10], 1, 'uniform', seed=1)()

try:
    NormalDist(0, -1)
    assert False, 'expected StatisticsError'
except StatisticsError as exc:
    assert str(exc) == 'sigma must be non-negative'
