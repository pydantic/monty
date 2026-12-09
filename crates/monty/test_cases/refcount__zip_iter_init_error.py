first = []
second = []

try:
    zip(0, first)
except TypeError:
    pass
else:
    assert False, 'expected TypeError'

try:
    zip(first, 0, second)
except TypeError:
    pass
else:
    assert False, 'expected TypeError'

# ref-counts={'first': 1, 'second': 1}
