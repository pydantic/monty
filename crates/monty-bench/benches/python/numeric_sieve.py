# Sieve of Eratosthenes up to 300,000.
# The inner loop is a `range` with a step that stores into a list of bools; the outer loop reads it.


def sieve(limit):
    flags = [True] * (limit + 1)
    flags[0] = False
    flags[1] = False
    i = 2
    while i * i <= limit:
        if flags[i]:
            for j in range(i * i, limit + 1, i):
                flags[j] = False
        i += 1
    count = 0
    for flag in flags:
        if flag:
            count += 1
    return count


assert sieve(300_000) == 25_997
