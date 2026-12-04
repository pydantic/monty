from itertools import combinations

scores = [left * right for left, right in combinations(range(350), 2) if left % 5 == 0]
assert len(scores) == 12_355
assert scores[0] == 0 and scores[-1] == 120_405
