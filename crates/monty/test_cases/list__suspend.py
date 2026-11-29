# /// monty
# call-external = true
# ///
class Source:
    def __init__(self):
        self.i = 0

    def __iter__(self):
        self.i = add_ints(self.i, 0)
        return self

    def __next__(self):
        self.i = add_ints(self.i, 1)
        if self.i > 3:
            raise StopIteration
        return self.i

assert list(Source()) == [1, 2, 3]
assert tuple(Source()) == (1, 2, 3)
assert tuple(map(lambda x: add_ints(x, 1), [1, 2])) == (2, 3)
original = (1, 2)
assert tuple(original) is original
assert tuple() is tuple([])
assert list(map(lambda x: add_ints(x, 1), [1, 2])) == [2, 3]
assert list(filter(lambda x: add_ints(x, 0), [0, 1, 2])) == [1, 2]

def generate():
    yield add_ints(1, 2)
    yield add_ints(2, 3)

assert list(generate()) == [3, 5]
assert tuple(generate()) == (3, 5)

class Bad(Source):
    def __next__(self):
        self.i = add_ints(self.i, 1)
        if self.i == 2:
            raise ValueError('failed')
        return self.i

try:
    list(Bad())
    assert False
except ValueError as exc:
    assert str(exc) == 'failed'

try:
    tuple(Bad())
    assert False
except ValueError as exc:
    assert str(exc) == 'failed'
