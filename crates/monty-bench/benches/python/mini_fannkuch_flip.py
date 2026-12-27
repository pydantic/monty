# Fannkuch(6) reverses prefixes of length 2 through 6 about equally often.
# Cycle through those lengths without generating permutations.


def flip_prefixes() -> list[int]:
    perm = [0, 1, 2, 3, 4, 5]
    for _ in range(200):
        for k in (1, 2, 3, 4, 5):
            perm[: k + 1] = perm[k::-1]
    return perm


assert flip_prefixes() == [4, 0, 3, 5, 1, 2]
