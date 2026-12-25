# Retain the ranges so this measures construction independently of iteration.
ranges = [range(i, i + 10, 2) for i in range(1_000)]
assert len(ranges) == 1_000 and ranges[-1] == range(999, 1009, 2)
