from itertools import combinations

total = 0
for a, b, c in combinations(range(100), 3):
    total += a * 10000 + b * 100 + c
assert total == 40_024_752_075
total
