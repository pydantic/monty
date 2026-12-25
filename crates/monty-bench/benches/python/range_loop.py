# A long loop isolates the cost of advancing the iterator.
for i in range(10_000):
    pass
assert i == 9_999
