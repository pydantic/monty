# Wide bounds keep the general heap-backed iteration path active.
for i in range(2**32, 2**32 + 10_000):
    pass
assert i == 2**32 + 9_999
