# Short inner loops exercise range construction and iterator setup.
total = 0
for _ in range(1_000):
    for i in range(5):
        total += i
assert total == 10_000
