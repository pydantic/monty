import gc

left = [[1], [2]]
right = [[3], [4]]

# The sources are reachable only through these iterators.
zipped = zip(left, right)
counted = enumerate(left, 2**70)
first = next(zipped)
pair = next(counted)
gc.collect()
assert next(zipped) == ([2], [4])
assert next(counted) == (2**70 + 1, [2])

# Releasing an iterator must release its sources, spent or not.
dropped = zip([[5]], [[6]])
dropped = None
dropped = enumerate([[7]])
next(dropped)
dropped = None

# A cycle through a source is collected.
cyclic = []
cyclic.append(zip(cyclic, cyclic))
cyclic.append(enumerate(cyclic))


def abandon_cycles():
    state = []
    state.append(zip(state))
    state.append(enumerate(state))


abandon_cycles()
gc.collect()

# A later argument failing must release the iterators already acquired.
try:
    zip(left, None)
    assert False, 'expected a non-iterable source to fail'
except TypeError as exc:
    assert str(exc) == "'NoneType' object is not iterable"

# A partial row is released when a later source runs out.
assert list(zip(left, [])) == []

# ref-counts={'gc': 1, 'left': 3, 'right': 2, 'zipped': 1, 'counted': 1, 'first': 1, 'pair': 1, 'cyclic': 4}
