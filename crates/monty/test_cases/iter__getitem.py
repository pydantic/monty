class Sequence:
    def __init__(self):
        self.calls = []

    def __getitem__(self, index):
        self.calls.append(index)
        return (10, 20)[index]


class Child(Sequence):
    pass


seq = Child()
it = iter(seq)
assert iter(it) is it
assert type(it).__name__ == 'iterator'
assert type(it) is not iter
assert not hasattr(iter, '__iter__')
assert not hasattr(iter, '__next__')
try:
    type(it)([1])
except TypeError as exc:
    assert str(exc) == "cannot create 'iterator' instances"
else:
    raise AssertionError('iterator type accepted a constructor argument')

# Each iterator remains a distinct dictionary key as it advances.
other = iter(seq)
keys = {it: 'first', other: 'second'}
assert seq.calls == []
assert next(it) == 10
assert list(it) == [20]
assert next(it, None) is None
assert seq.calls == [0, 1, 2]
assert keys[it] == 'first'
assert keys[other] == 'second'
assert other.__iter__() is other
assert other.__next__() == 10
assert [x for x in seq] == [10, 20]
assert 20 in seq
a, b = seq
assert (a, b) == (10, 20)


class Explicit(Sequence):
    def __iter__(self):
        return iter([42])


assert list(Explicit()) == [42]


class Disabled(Sequence):
    __iter__ = None


try:
    iter(Disabled())
except TypeError:
    pass
else:
    raise AssertionError('explicit opt-out ignored')


class Retry:
    def __init__(self):
        self.calls = []

    def __getitem__(self, index):
        self.calls.append(index)
        if len(self.calls) == 1:
            raise KeyError('retry')
        if index == 1:
            raise StopIteration
        return index


retry = Retry()
items = iter(retry)
try:
    next(items)
except KeyError:
    pass
else:
    raise AssertionError('expected KeyError')
assert next(items) == 0
assert next(items, None) is None
assert next(items, None) is None
assert retry.calls == [0, 0, 1]


# Both calls read index zero and resume at one on CPython 3.15.3.
class Recursive:
    def __init__(self):
        self.items = iter(self)
        self.calls = []

    def __getitem__(self, index):
        self.calls.append(index)
        if len(self.calls) == 1:
            return next(self.items)
        return index


recursive = Recursive()
assert next(recursive.items) == 0
assert next(recursive.items) == 1
assert recursive.calls == [0, 0, 1]


# The outer call can return a value after the inner call exhausts the iterator.
class ExhaustDuringLookup(Recursive):
    def __getitem__(self, index):
        self.calls.append(index)
        if len(self.calls) == 1:
            return next(self.items, 42)
        raise IndexError


nested = ExhaustDuringLookup()
assert next(nested.items) == 42
assert next(nested.items, None) is None
assert nested.calls == [0, 0]
