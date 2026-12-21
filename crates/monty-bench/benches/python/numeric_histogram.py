# Bins 100,000 floats into 50 equal-width buckets, once into a list and once into a dict.
# Each iteration converts a float to an int and updates a count at a computed index or key.


def histogram_list(values, lo, hi, bins):
    counts = [0] * bins
    width = (hi - lo) / bins
    for v in values:
        b = int((v - lo) / width)
        if b == bins:
            b -= 1
        counts[b] += 1
    return counts


def histogram_dict(values, lo, hi, bins):
    counts = {}
    width = (hi - lo) / bins
    for v in values:
        b = int((v - lo) / width)
        counts[b] = counts.get(b, 0) + 1
    return counts


values = [((i * 7919) % 10_007) / 100.0 for i in range(100_000)]
as_list = histogram_list(values, 0.0, 100.07, 50)
as_dict = histogram_dict(values, 0.0, 100.07, 50)
assert sum(as_list) == 100_000
assert (as_list[0], as_list[49]) == (2_008, 2_000)
assert [as_dict[b] for b in range(50)] == as_list
