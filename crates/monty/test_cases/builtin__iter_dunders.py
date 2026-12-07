# /// monty
# mount-fs = true
# ///
import csv
from io import StringIO
from itertools import chain

iterators = [
    iter([1, 2]),
    iter((1, 2)),
    iter(range(1, 3)),
    iter({1: None, 2: None}),
    iter(bytes([1, 2])),
    map(int, ['1', '2']),
    filter(bool, [0, 1, 2]),
    chain([1], [2]),
    (i for i in [1, 2]),
]

for iterator in iterators:
    assert iterator.__iter__() is iterator
    assert type(iterator).__iter__(iterator) is iterator
    advance = getattr(iterator, ''.join(['__', 'next__']))
    assert advance.__self__ is iterator
    assert type(iterator).__next__(iterator) == 1
    assert advance() == 2
    assert next(iterator, 'exhausted') == 'exhausted'
    try:
        advance()
    except StopIteration:
        pass
    else:
        assert False, 'saved __next__ advanced an exhausted iterator'

assert not hasattr([], '__next__')
assert not hasattr(csv.writer(StringIO()), '__next__')

advance = iter([1]).__next__
try:
    advance(0)
except TypeError as exc:
    assert str(exc) == 'expected 0 arguments, got 1'
else:
    assert False, '__next__ accepted a positional argument'
try:
    advance(unexpected=0)
except TypeError as exc:
    assert str(exc) == 'wrapper __next__() takes no keyword arguments'
else:
    assert False, '__next__ accepted a keyword argument'
assert advance() == 1

path = root / 'iterator.txt'
path.write_text('first\nsecond\n')
with open(path) as stream:
    assert stream.__iter__() is stream
    advance = stream.__next__
    assert advance() == 'first\n'
    assert next(stream) == 'second\n'
    try:
        advance()
    except StopIteration:
        pass
    else:
        assert False, 'saved __next__ advanced an exhausted file'

try:
    stream.__iter__()
except ValueError:
    pass
else:
    assert False, '__iter__ accepted a closed file'
