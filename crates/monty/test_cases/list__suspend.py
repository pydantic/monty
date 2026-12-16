# /// monty
# call-external = true
# ///
# add_ints is a host function, so each call suspends Monty until the host returns.
from collections import Counter, defaultdict, deque
from itertools import islice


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
assert set(Source()) == {1, 2, 3}
assert list(deque(Source(), 2)) == [2, 3]
assert list(deque(Source(), 0)) == []
assert frozenset(Source()) == frozenset({1, 2, 3})
assert tuple(map(lambda x: add_ints(x, 1), [1, 2])) == (2, 3)
original = (1, 2)
assert tuple(original) is original
assert tuple() is tuple([])
assert list(map(lambda x: add_ints(x, 1), islice(range(4), 1, 3))) == [2, 3]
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
    assert False, 'list accepted a failing iterator'
except ValueError as exc:
    assert str(exc) == 'failed'

try:
    tuple(Bad())
    assert False, 'tuple accepted a failing iterator'
except ValueError as exc:
    assert str(exc) == 'failed'

for constructor in (set, frozenset):
    events = []

    class Key:
        def __hash__(self):
            events.append('hash')
            return 1

    def keys():
        events.append('first')
        yield Key()
        events.append('second')
        yield add_ints(1, 0)

    constructor(keys())
    assert events == ['first', 'hash', 'second']


def pairs():
    yield ('first', add_ints(1, 0))
    yield ('second', add_ints(2, 0))


assert dict(pairs(), third=3) == {'first': 1, 'second': 2, 'third': 3}
try:
    dict(iter([('ok', 1), ('short',)]))
    assert False, 'dict accepted a one-item pair'
except ValueError as exc:
    assert str(exc) == 'dictionary update sequence element #1 has length 1; 2 is required'


class Pair:
    def __iter__(self):
        yield 'inner'
        yield add_ints(3, 4)


assert dict([('first', 1), Pair(), ('last', 3)]) == {'first': 1, 'inner': 7, 'last': 3}
assert defaultdict(int, [Pair()]) == {'inner': 7}
assert dict([('first', 1), ('first', 2)], first=3) == {'first': 3}

mutable_pairs = []


class AppendingKey:
    def __hash__(self):
        if len(mutable_pairs) == 1:
            mutable_pairs.append(Pair())
        return 1


mutable_pairs.append((AppendingKey(), 1))
assert dict(mutable_pairs)['inner'] == 7


class IndexByte:
    def __index__(self):
        return 255


assert bytes(x for x in (False, IndexByte(), True)) == b'\x00\xff\x01'
assert bytes(Source()) == b'\x01\x02\x03'
events = []


def bad_bytes():
    events.append('first')
    yield 256
    events.append('second')
    yield add_ints(1, 0)


try:
    bytes(bad_bytes())
    assert False, 'bytes accepted an item outside 0..255'
except ValueError:
    pass
assert events == ['first']

assert Counter(Source()) == {1: 1, 2: 1, 3: 1}
assert Counter(Source(), x=2)['x'] == 2
counts = defaultdict(int, pairs(), first=9, extra=3)
assert list(counts.items()) == [('first', 9), ('second', 2), ('extra', 3)]
assert counts['missing'] == 0

for constructor, bad in ((set, []), (frozenset, []), (Counter, []), (dict, ([], 1))):
    observed = []

    def invalid_first():
        observed.append('first')
        yield bad
        observed.append('second')
        yield add_ints(1, 0)

    try:
        constructor(invalid_first())
        assert False, f'{constructor.__name__} accepted an invalid first item'
    except TypeError:
        pass
    assert observed == ['first']
