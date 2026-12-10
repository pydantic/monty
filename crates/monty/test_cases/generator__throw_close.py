from io import StringIO

# === throw injects the same exception object at the paused yield ===
log = []
value = ValueError('injected')


def handle():
    try:
        yield 'ready'
    except ValueError as exc:
        yield exc
    finally:
        log.append('finally')
    return 42


g = handle()
assert next(g) == 'ready'
throw = g.throw
assert throw(value) is value
try:
    next(g)
except StopIteration as exc:
    assert exc.value == 42
else:
    assert False, 'expected StopIteration'
assert log == ['finally']

# === An invalid throw does not resume the generator ===
g = handle()
assert next(g) == 'ready'
for args, message in [
    ((), 'throw expected at least 1 argument, got 0'),
    ((1,), 'exceptions must be classes or instances deriving from BaseException, not int'),
]:
    try:
        g.throw(*args)
    except TypeError as exc:
        assert str(exc) == message
    else:
        assert False, 'expected TypeError'
assert type(g.throw(ValueError)) is ValueError
assert g.close() is None

# === An unstarted generator does not handle the exception; exhausted ones re-raise it ===
log.clear()
g = handle()
for _ in range(2):
    try:
        g.throw(value)
    except ValueError as exc:
        assert exc is value
    else:
        assert False, 'expected ValueError'
assert next(g, None) is None
assert handle().close() is None
assert log == []

# === close raises GeneratorExit, which is outside the Exception hierarchy ===
assert issubclass(GeneratorExit, BaseException)
assert not issubclass(GeneratorExit, Exception), 'GeneratorExit must not derive from Exception'


def returns_on_close():
    try:
        yield 'ready'
    except GeneratorExit:
        return value


g = returns_on_close()
assert next(g) == 'ready'
close = g.close
assert close() is value
assert g.close() is None
assert next(g, None) is None


def yields_on_close():
    try:
        yield 'ready'
    except GeneratorExit:
        yield 'ignored'
    finally:
        log.append('closed')


g = yields_on_close()
assert next(g) == 'ready'
try:
    g.close()
except RuntimeError as exc:
    assert str(exc) == 'generator ignored GeneratorExit'
else:
    assert False, 'expected RuntimeError'
assert log == []
assert g.close() is None
assert log == ['closed']


# === A generator cannot be re-entered during its own cleanup ===
def reenter():
    try:
        yield 'ready'
    finally:
        try:
            reentrant.close()
        except ValueError as exc:
            assert str(exc) == 'generator already executing'
        else:
            assert False, 'expected ValueError from close'
        try:
            reentrant.throw(value)
        except ValueError as exc:
            assert str(exc) == 'generator already executing'
        else:
            assert False, 'expected ValueError from throw'


reentrant = reenter()
assert next(reentrant) == 'ready'
assert reentrant.close() is None

# === Throwing through a chain of generators forwards yielded and returned values ===
log.clear()


def delegate(source):
    try:
        result = yield from source
        yield ('result', result)
    finally:
        log.append('delegate')


g = delegate(delegate(handle()))
assert next(g) == 'ready'
assert g.throw(value) is value
assert next(g) == ('result', 42)
assert g.close() is None
assert log == ['finally', 'delegate', 'delegate']


# === A user's iterator can handle throw and provide the result of yield from ===
class WithThrow:
    def __iter__(self):
        return self

    def __next__(self):
        return 'ready'

    def throw(self, exc):
        if exc is value:
            return exc
        raise StopIteration(exc)

    def close(self):
        log.append('iterator closed')


g = delegate(WithThrow())
assert next(g) == 'ready'
assert g.throw(value) is value
assert g.throw(ValueError) == ('result', ValueError)
assert g.close() is None


# === An exception without a delegate throw method is delivered at yield from ===
def from_tuple():
    try:
        returned = yield from (1, 2)
    except ValueError as exc:
        yield exc
    else:
        yield returned


g = from_tuple()
assert next(g) == 1
assert g.throw(value) is value
g = from_tuple()
assert next(g) == 1
assert g.throw(StopIteration('original')) == 'original'
assert g.close() is None

# === Closing delegates to both native and Python iterators before unwinding ===
log.clear()
g = delegate(delegate(WithThrow()))
assert next(g) == 'ready'
assert g.close() is None
assert log == ['iterator closed', 'delegate', 'delegate']

stream = StringIO('line\n')
g = delegate(stream)
assert next(g) == 'line\n'
assert g.close() is None
assert stream.closed is True


class CloseWithResult(WithThrow):
    def close(self):
        raise StopIteration(value)


def return_delegated_result(source):
    return (yield from source)


g = return_delegated_result(CloseWithResult())
assert next(g) == 'ready'
assert g.close() is value
