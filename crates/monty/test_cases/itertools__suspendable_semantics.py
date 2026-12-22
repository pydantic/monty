import itertools


class Source:
    def __init__(self, fail_at=None):
        self.iterations = 0
        self.pulls = 0
        self.fail_at = fail_at

    def __iter__(self):
        self.iterations += 1
        return self

    def __next__(self):
        self.pulls += 1
        if self.pulls == self.fail_at:
            raise ValueError('bad item')
        if self.pulls > 4:
            raise StopIteration('source is spent')
        return self.pulls


def test_source_error(wrap, restart):
    src = Source(fail_at=2)
    values = wrap(src)
    try:
        # Some adaptors pull ahead before yielding their first item.
        next(values)
        next(values)
        assert False
    except ValueError as exc:
        assert str(exc) == 'bad item'
    assert next(values, None) == restart


test_source_error(itertools.pairwise, None)
test_source_error(lambda s: itertools.islice(s, 3, None), None)
test_source_error(lambda s: itertools.batched(s, 3), None)
test_source_error(lambda s: itertools.zip_longest(s, [8, 9]), None)
test_source_error(itertools.chain, 3)
test_source_error(itertools.cycle, 3)
test_source_error(lambda s: itertools.tee(s)[0], 3)

for source in (Source(), iter([1, 2, 3, 4])):
    assert list(itertools.islice(source, 3, 1)) == []
    assert next(source) == 4

for source in (Source(), iter([1, 2, 3, 4])):
    assert list(itertools.islice(source, 0, 3, 10)) == [1]
    assert next(source) == 4

for wrap in (itertools.pairwise, lambda s: itertools.islice(s, 5, None), lambda s: itertools.compress([1], s)):
    source = Source()
    for _ in range(4):
        next(source)
    try:
        next(wrap(source))
        assert False
    except StopIteration as exc:
        assert str(exc) == 'source is spent'

source = Source()
assert itertools.tee(source, 0) == ()
assert source.iterations == source.pulls == 0
a, b = itertools.tee(source)
assert source.iterations == 2
assert source.pulls == 0
assert next(b) == next(a) == 1
assert source.pulls == 1

source = Source()
chained = itertools.chain([0], source)
assert source.iterations == 0
assert next(chained) == 0
assert source.iterations == 0
assert next(chained) == 1
assert source.iterations == 1

source = Source()
combined = itertools.combinations(source, 2)
assert (source.iterations, source.pulls) == (1, 5)
assert next(combined) == (1, 2)

for call, message in (
    (lambda: itertools.zip_longest(Source(), fillvalue=0, bogus=1), 'zip_longest() got an unexpected keyword argument'),
    (lambda: itertools.product(Source(), repeat=2, bogus=1), 'product() takes at most 1 keyword argument (2 given)'),
):
    try:
        call()
        assert False
    except TypeError as exc:
        assert str(exc) == message


class BadIndex:
    def __index__(self):
        raise RuntimeError('bad index')


# Replacing the conversion error also releases the original exception.
try:
    itertools.islice([], BadIndex())
    assert False, 'expected invalid stop'
except ValueError as exc:
    assert str(exc) == 'Stop argument for islice() must be None or an integer: 0 <= x <= sys.maxsize.'
