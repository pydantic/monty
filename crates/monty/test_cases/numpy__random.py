import random
import sys

import numpy as np
import numpy.random
from numpy import random as np_random
from numpy.random import RandomState, default_rng


def near(actual, expected):
    """Whether every element is within a few ulps: `log` differs in the last bit between platforms."""
    actual, expected = np.asarray(actual), np.asarray(expected)
    return actual.shape == expected.shape and bool((np.abs(actual - expected) <= 1e-12 * (1 + np.abs(expected))).all())


# === the module and its names ===
assert np_random is np.random
assert numpy.random is np.random
assert RandomState is np.random.RandomState
assert default_rng is np.random.default_rng

# === seeded uniform draws match NumPy ===
np.random.seed(42)
assert np.random.rand() == 0.3745401188473625
assert np.random.rand(3).tolist() == [0.9507143064099162, 0.7319939418114051, 0.5986584841970366]
assert np.random.rand(2, 2).tolist() == [
    [0.15601864044243652, 0.15599452033620265],
    [0.05808361216819946, 0.8661761457749352],
]
assert np.random.random() == 0.6011150117432088
assert np.random.random(2).tolist() == [0.7080725777960455, 0.020584494295802447]
assert np.random.random((1, 2)).tolist() == [[0.9699098521619943, 0.8324426408004217]]
assert np.random.random_sample(2).tolist() == [0.21233911067827616, 0.18182496720710062]
assert np.random.uniform() == 0.18340450985343382
assert np.random.uniform(size=2).tolist() == [0.3042422429595377, 0.5247564316322378]
assert np.random.rand(2, 0).shape == (2, 0)
assert np.random.rand(3).dtype == np.float64
assert (type(np.random.rand()) is float) == True
assert (np.random.seed(7) is None) == True
np.random.seed(0)
assert np.random.rand(2).tolist() == [0.5488135039273248, 0.7151893663724195]
np.random.seed(2**32 - 1)
assert np.random.rand(2).tolist() == [0.0976320289940138, 0.9123828453026218]
np.random.seed(0)
# the stream does not depend on how it is cut into calls
assert (np.random.rand(), np.random.rand()) == (0.5488135039273248, 0.7151893663724195)

# === seeded integer draws match NumPy ===
np.random.seed(42)
assert np.random.randint(0, 10, 8).tolist() == [6, 3, 7, 4, 6, 9, 2, 6]
assert np.random.randint(-5, 100, size=(2, 3)).tolist() == [[69, 69, 82], [94, 98, 18]]
assert np.random.randint(7, size=4).tolist() == [2, 5, 4, 1]
assert np.random.randint(3, 1000) == 346
# int64 is named: on Windows the default is a C long, which is 32 bits
assert np.random.randint(0, 2**40, 3, dtype=np.int64).tolist() == [1013348367773, 158917134721, 824600269755]
assert np.random.randint(0, 2**32, 3, dtype=np.int64).tolist() == [787716372, 2652062880, 1306710475]
assert np.random.randint(-(2**63), 2**63 - 1, 2, dtype=np.int64).tolist() == [
    2059637314054156309,
    -9093021650171727125,
]
assert np.random.randint(5, 6, 3).tolist() == [5, 5, 5]
assert np.random.randint(low=1, high=3, size=4).tolist() == [1, 1, 1, 1]
assert np.random.randint(10, dtype=int) == 9
assert np.random.randint(10, dtype=np.int64) == 2
assert np.random.randint(3, size=0).tolist() == []
# without a dtype NumPy's legacy randint gives a C long, which is int32 on Windows
assert np.random.randint(3, size=2, dtype=np.int64).dtype == np.int64
assert (type(np.random.randint(3)) is int) == True
try:
    np.random.randint(5, 5)
    assert False, 'expected an empty range to fail'
except ValueError as exc:
    assert str(exc) == 'low >= high'
try:
    np.random.randint(0)
    assert False, 'expected an empty range to fail'
except ValueError as exc:
    assert str(exc) == 'high <= 0'
try:
    np.random.randint(2, size=-1)
    assert False, 'expected a negative size to fail'
except ValueError as exc:
    assert str(exc) == 'negative dimensions are not allowed'

# === shuffle and permutation ===
np.random.seed(42)
assert np.random.permutation(10).tolist() == [8, 1, 5, 0, 7, 2, 9, 4, 3, 6]
s = np.arange(10, 20)
assert (np.random.shuffle(s) is None) == True
assert s.tolist() == [10, 11, 18, 15, 13, 14, 17, 19, 16, 12]
s2 = np.arange(12).reshape(4, 3)
np.random.shuffle(s2)
# rows move whole
assert s2.tolist() == [[9, 10, 11], [6, 7, 8], [3, 4, 5], [0, 1, 2]]
col = s2[:, 0]
np.random.shuffle(col)
# a view shuffles the elements it shares
assert s2.tolist() == [[9, 10, 11], [3, 7, 8], [6, 4, 5], [0, 1, 2]]
names = ['a', 'b', 'c', 'd', 'e', 'f']
np.random.shuffle(names)
assert names == ['c', 'f', 'e', 'a', 'd', 'b']
assert np.random.permutation(np.array([1.5, 2.5, 3.5, 4.5])).tolist() == [3.5, 1.5, 4.5, 2.5]
assert np.random.permutation([[1, 2], [3, 4], [5, 6]]).tolist() == [[3, 4], [5, 6], [1, 2]]
assert np.random.permutation(0).tolist() == []
assert np.random.permutation(1).tolist() == [0]
# the legacy generator's default integer is a C long, which is 32 bits on Windows
if sys.platform == 'win32':
    assert np.random.permutation(4).dtype == np.int32
else:
    assert np.random.permutation(4).dtype == np.int64
one = [5]
np.random.shuffle(one)
assert one == [5]
none = []
np.random.shuffle(none)
assert none == []
try:
    np.random.shuffle(5)
    assert False, 'expected shuffling an int to fail'
except TypeError as exc:
    assert str(exc) == "object of type 'int' has no len()"
try:
    np.random.shuffle((1, 2))
    assert False, 'expected shuffling a tuple to fail'
except TypeError as exc:
    assert str(exc) == "'tuple' object does not support item assignment"
try:
    np.random.shuffle(np.array(5))
    assert False, 'expected shuffling a 0-d array to fail'
except TypeError as exc:
    assert str(exc) == 'len() of unsized object'
try:
    np.random.permutation(2.5)
    assert False, 'expected a float to fail'
except IndexError as exc:
    assert str(exc) == 'x must be an integer or at least 1-dimensional'

# === choice ===
np.random.seed(42)
assert np.random.choice(5, 6).tolist() == [3, 4, 2, 4, 4, 1]
assert np.random.choice(5) == 2
assert np.random.choice([10, 20, 30], 5).tolist() == [30, 30, 30, 10, 30]
assert np.random.choice(np.array([1.5, 2.5]), (2, 2)).tolist() == [[2.5, 1.5], [2.5, 2.5]]
assert np.random.choice([10, 20, 30]) == 20
assert np.random.choice((4, 5, 6), size=2).tolist() == [5, 5]
assert (np.random.choice(['a', 'b', 'c']) in ('a', 'b', 'c')) == True
assert np.random.choice(8, 3, replace=False).tolist() == [5, 2, 7]
assert np.random.choice([5, 6, 7, 8], size=4, replace=False).tolist() == [6, 5, 8, 7]
assert np.random.choice(4, 6, p=[0.1, 0.2, 0.3, 0.4]).tolist() == [1, 1, 2, 2, 3, 1]
assert np.random.choice(4, p=[0.1, 0.2, 0.3, 0.4]) == 2
assert np.random.choice([1.5, 2.5], 3, p=np.array([0.5, 0.5])).tolist() == [2.5, 1.5, 2.5]
assert np.random.choice(3, 4, p=[0, 1, 0]).tolist() == [1, 1, 1, 1]
assert np.random.choice(a=3, size=2, replace=True).tolist() == [1, 1]
assert np.random.choice(3, size=0).tolist() == []
if sys.platform == 'win32':
    assert np.random.choice(3, 2).dtype == np.int32
else:
    assert np.random.choice(3, 2).dtype == np.int64
assert (type(np.random.choice(3)) is int) == True
try:
    np.random.choice(5, 6, replace=False)
    assert False, 'expected too large a sample to fail'
except ValueError as exc:
    assert str(exc) == "Cannot take a larger sample than population when 'replace=False'"
try:
    np.random.choice([])
    assert False, 'expected an empty population to fail'
except ValueError as exc:
    assert str(exc) == "'a' cannot be empty unless no samples are taken"
try:
    np.random.choice(0)
    assert False, 'expected an empty population to fail'
except ValueError as exc:
    assert str(exc) == 'a must be greater than 0 unless no samples are taken'
try:
    np.random.choice(2.5)
    assert False, 'expected a float population to fail'
except ValueError as exc:
    assert str(exc) == 'a must be 1-dimensional or an integer'
try:
    np.random.choice(np.zeros((2, 2)))
    assert False, 'expected a 2-D population to fail'
except ValueError as exc:
    assert str(exc) == 'a must be 1-dimensional'
try:
    np.random.choice(3, p=[0.5, 0.2, 0.2])
    assert False, 'expected probabilities not summing to one to fail'
except ValueError as exc:
    assert str(exc) == 'probabilities do not sum to 1'
try:
    np.random.choice(3, p=[0.5, 0.5])
    assert False, 'expected too few probabilities to fail'
except ValueError as exc:
    assert str(exc) == "'a' and 'p' must have same size"
try:
    np.random.choice(3, p=[-0.5, 1.0, 0.5])
    assert False, 'expected a negative probability to fail'
except ValueError as exc:
    assert str(exc) == 'probabilities are not non-negative'

# === RandomState ===
rs = np.random.RandomState(42)
assert rs.rand(2).tolist() == [0.3745401188473625, 0.9507143064099162]
assert rs.randint(5, size=3).tolist() == [2, 4, 4]
assert rs.permutation(4).tolist() == [3, 0, 1, 2]
assert rs.choice(5, 2).tolist() == [2, 2]
assert rs.random_sample(2).tolist() == [0.8661761457749352, 0.6011150117432088]
assert rs.random() == 0.7080725777960455
assert rs.uniform(size=1).tolist() == [0.020584494295802447]
rs.seed(42)
assert rs.rand(2).tolist() == [0.3745401188473625, 0.9507143064099162]
rs2 = np.random.RandomState(seed=42)
# an instance has its own stream
assert rs2.rand(2).tolist() == [0.3745401188473625, 0.9507143064099162]
np.random.seed(42)
np.random.rand(5)
assert rs2.randint(5, size=3).tolist() == [2, 4, 4]
order = [3, 4, 5, 6, 7, 8]
rs2.shuffle(order)
assert order == [8, 3, 6, 7, 5, 4]
assert isinstance(rs, np.random.RandomState) == True
assert repr(rs)[:21] == 'RandomState(MT19937) '
assert type(rs).__name__ == 'RandomState'
try:
    np.random.RandomState(-1)
    assert False, 'expected a negative seed to fail'
except ValueError as exc:
    assert str(exc) == 'Seed must be between 0 and 2**32 - 1'
try:
    np.random.seed(2**32)
    assert False, 'expected too large a seed to fail'
except ValueError as exc:
    assert str(exc) == 'Seed must be between 0 and 2**32 - 1'
try:
    np.random.seed(-1)
    assert False, 'expected a negative seed to fail'
except ValueError as exc:
    assert str(exc) == 'Seed must be between 0 and 2**32 - 1'
# === seeded normal draws match NumPy ===
np.random.seed(42)
assert near(
    np.random.randn(5),
    [0.4967141530112327, -0.13826430117118466, 0.6476885381006925, 1.5230298564080254, -0.23415337472333597],
)
assert near(
    np.random.randn(2, 3),
    [
        [-0.23413695694918055, 1.5792128155073915, 0.7674347291529088],
        [-0.4694743859349521, 0.5425600435859647, -0.46341769281246226],
    ],
)
assert near(
    np.random.normal(3.0, 0.5, 4), [2.7671351232148718, 3.1209811357830173, 2.043359877671101, 2.137541083743484]
)
assert near(np.random.normal(size=3, loc=-2), [-2.562287529240973, -3.0128311203344236, -1.685752667404726])
assert near(np.random.standard_normal(3), [-0.9080240755212111, -1.4123037013352917, 1.465648768921554])
assert near(
    np.random.uniform(2.5, 7.0, 4), [3.398532019712619, 4.8140549728612525, 5.165865559879191, 2.70902685723999]
)
assert near(np.random.uniform(low=-1, high=1, size=(1, 2)), [[0.21508970380287673, -0.6589517526254169]])
np.random.seed(5)
np.random.randn(3)
np.random.seed(5)
# seeding drops the spare deviate of the last pair
assert near(np.random.randn(2), [0.44122748688504143, -0.33087015189408764])
rs = np.random.RandomState(5)
assert near(rs.normal(1, 2, 2), [1.8824549737700829, 0.3382596962118247])
assert near(rs.standard_normal(2), [2.43077118700778, -0.2520921296030769])
assert near(rs.randn(1), [0.10960984157818278])
# === scalars and shapes of the normal functions ===
assert type(np.random.randn()) is float
assert type(np.random.normal()) is float
assert type(np.random.standard_normal()) is float
assert np.random.randn(2, 3).shape == (2, 3)
assert np.random.normal(size=(2, 1, 2)).shape == (2, 1, 2)
assert np.random.randn(4).dtype == np.float64
assert np.random.normal(5, 0, 3).tolist() == [5.0, 5.0, 5.0]
try:
    np.random.normal(0, -1)
    assert False, 'expected a negative scale to fail'
except ValueError as exc:
    assert str(exc) == 'scale < 0'

# === the draws have the distributions asked for ===
np.random.seed(123)
big = np.random.randn(100_000)
assert abs(float(big.mean())) < 0.02
assert abs(float(big.std()) - 1) < 0.02
assert abs(float(np.random.rand(100_000).mean()) - 0.5) < 0.01
assert abs(float(np.random.randint(0, 10, 100_000).mean()) - 4.5) < 0.05
assert abs(float(np.random.normal(10, 2, 100_000).mean()) - 10) < 0.05
assert abs(float(np.random.uniform(-3, 5, 100_000).mean()) - 1) < 0.05
picks = np.random.choice(3, 100_000, p=[0.2, 0.3, 0.5])
assert abs(float((picks == 2).mean()) - 0.5) < 0.01
assert sorted(np.random.permutation(50).tolist()) == list(range(50))

# === default_rng ===
# its streams are Monty's own, so only their properties are checked
rng = default_rng(3)
assert isinstance(rng, np.random.Generator)
assert type(rng).__name__ == 'Generator'
assert repr(rng)[:10] == 'Generator('
assert type(rng.random()) is float
assert rng.random((2, 2)).shape == (2, 2)
assert rng.random(3).dtype == np.float64
unit = rng.random(1000)
assert bool(((unit >= 0) & (unit < 1)).all())
assert rng.integers(5, size=3).dtype == np.int64
assert int(rng.integers(3)) in (0, 1, 2)
low_high = rng.integers(1, 5, 1000)
assert int(low_high.min()) == 1
assert int(low_high.max()) == 4
closed = rng.integers(1, 5, size=1000, endpoint=True)
assert int(closed.max()) == 5
assert int(rng.integers(4, 4, endpoint=True)) == 4
assert rng.uniform(1, 2, 4).shape == (4,)
between = rng.uniform(1, 2, 100)
assert bool(((between >= 1) & (between < 2)).all())
assert rng.normal(size=3).shape == (3,)
assert rng.standard_normal(2).shape == (2,)
assert abs(float(rng.normal(10, 2, 100_000).mean()) - 10) < 0.05
assert sorted(rng.permutation(5).tolist()) == [0, 1, 2, 3, 4]
assert rng.choice([1, 2, 3], 2).shape == (2,)
assert sorted(rng.choice(5, 5, replace=False).tolist()) == [0, 1, 2, 3, 4]
deck = np.arange(5)
rng.shuffle(deck)
assert sorted(deck.tolist()) == [0, 1, 2, 3, 4]
# the same seed gives the same stream, and another seed another
first, second = default_rng(7), np.random.default_rng(seed=7)
assert first.random(3).tolist() == second.random(3).tolist()
assert first.integers(100, size=5).tolist() == second.integers(100, size=5).tolist()
assert default_rng(1).random() != default_rng(2).random()
assert default_rng(2**40).random() != default_rng(2**40 + 1).random()
try:
    default_rng(-1)
    assert False, 'expected a negative seed to fail'
except ValueError as exc:
    assert str(exc) == 'expected non-negative integer'
try:
    default_rng().integers(5, 5)
    assert False, 'expected an empty range to fail'
except ValueError as exc:
    assert str(exc) == 'low >= high'
assert not hasattr(rng, 'seed'), 'a Generator has no seed method'
assert not hasattr(rng, 'rand'), 'a Generator has no rand method'
assert not hasattr(RandomState(1), 'integers'), 'a RandomState has no integers method'

# === unseeded generators ===
assert 0 <= default_rng().random() < 1
assert default_rng().random() != default_rng().random()
assert RandomState().rand() != RandomState().rand()
np.random.seed()
assert 0 <= np.random.rand() < 1

# === numpy.random and random keep separate streams ===
random.seed(1)
np.random.seed(1)
before = random.random()
np.random.rand(5)
random.seed(1)
assert random.random() == before
np.random.seed(1)
after = np.random.rand()
random.random()
np.random.seed(1)
assert np.random.rand() == after

# === choice with NaN probabilities, and from an empty population ===
try:
    np.random.choice(3, size=2, p=[0.5, np.nan, 0.5])
    assert False, 'expected NaN probabilities to fail'
except ValueError as exc:
    assert str(exc) == 'probabilities contain NaN'
assert np.random.choice(0, size=0).tolist() == []
assert default_rng(0).choice([], size=0).tolist() == []
assert default_rng(0).choice([], size=(2, 0)).shape == (2, 0)
try:
    np.random.choice(0, size=1)
    assert False, 'expected an empty population to fail'
except ValueError as exc:
    assert str(exc) == 'a must be greater than 0 unless no samples are taken'

# === endpoint belongs to Generator.integers only ===
try:
    np.random.randint(0, 5, endpoint=True)
    assert False, 'expected endpoint to be rejected'
except TypeError as exc:
    assert str(exc) == "randint() got an unexpected keyword argument 'endpoint'"
assert int(default_rng(0).integers(3, 3, endpoint=True)) == 3

# === one draw from a nested list is refused like any other ===
try:
    np.random.choice([[1, 2], [3, 4]])
    assert False, 'expected a nested population to fail'
except ValueError as exc:
    assert str(exc) == 'a must be 1-dimensional'
