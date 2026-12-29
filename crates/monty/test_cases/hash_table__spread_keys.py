# Number keys whose hashes agree on their low or high bits, which a table must still tell apart.

# === Ints that are multiples of a large power of two ===
for shift in [16, 32, 48]:
    d = {i << shift: i for i in range(2000)}
    assert len(d) == 2000
    assert [d[i << shift] for i in range(2000)] == list(range(2000))
    assert d.get((5 << shift) + 1) is None
    del d[7 << shift]
    assert d.get(7 << shift) is None
    assert d[8 << shift] == 8

# === Floats, whose hashes differ only in the high bits ===
halves = {i + 0.5: i for i in range(2000)}
assert len(halves) == 2000
assert [halves[i + 0.5] for i in range(2000)] == list(range(2000))
assert halves.get(1234.25) is None

# === Equal numbers of different types share an entry ===
mixed = {1: 'int', 2**70: 'big'}
mixed[1.0] = 'float'
mixed[True] = 'bool'
mixed[float(2**70)] = 'big float'
assert mixed == {1: 'bool', 2**70: 'big float'}
assert [type(key) for key in mixed] == [int, int]

# === Consecutive ints from several starting points ===
for start in [-500, 548_576, (1 << 27) - 500, (1 << 63) - 1500, -(1 << 63) + 1]:
    run = set(range(start, start + 1000))
    assert len(run) == 1000
    assert [i for i in range(start - 1, start + 1001) if i not in run] == [start - 1, start + 1000]
    assert run == run.copy()
