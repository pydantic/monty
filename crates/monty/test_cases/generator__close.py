# === close runs pending finally blocks and stops the generator ===
events = []


def cleanup():
    try:
        yield 'first'
        yield 'second'
    finally:
        events.append('closed')


g = cleanup()
assert next(g) == 'first'
assert g.close() is None
assert events == ['closed']
assert next(g, 'end') == 'end'
# closing again is a no-op
assert g.close() is None
assert events == ['closed']

# === a generator that never started runs none of its body ===


def never():
    events.append('started')
    try:
        yield 1
    finally:
        events.append('closed')


n = never()
assert n.close() is None
assert events == ['closed']
assert next(n, 'end') == 'end'

# === except GeneratorExit sees it and stops quietly ===


def catches():
    try:
        yield 1
    except GeneratorExit as exc:
        events.append(type(exc).__name__)


c = catches()
next(c)
assert c.close() is None
assert events == ['closed', 'GeneratorExit']

# === except Exception does not catch it ===


def misses():
    try:
        yield 1
    except Exception:
        events.append('caught-exception')
        yield 2


m = misses()
next(m)
assert m.close() is None
assert events == ['closed', 'GeneratorExit']

# === a generator that yields again instead of stopping is an error ===


def ignores():
    try:
        yield 1
    except GeneratorExit:
        yield 2


i = ignores()
next(i)
try:
    i.close()
    assert False, 'expected RuntimeError'
except RuntimeError as exc:
    assert str(exc) == 'generator ignored GeneratorExit'

# === another exception the generator raises propagates ===


def broken():
    try:
        yield 1
    finally:
        raise ValueError('cleanup failed')


b = broken()
next(b)
try:
    b.close()
    assert False, 'expected ValueError'
except ValueError as exc:
    assert str(exc) == 'cleanup failed'

# === GeneratorExit is a BaseException, not an Exception ===
assert issubclass(GeneratorExit, BaseException)
assert not issubclass(GeneratorExit, Exception)
assert str(GeneratorExit('bye')) == 'bye'
assert GeneratorExit().args == ()

# === a running generator cannot be closed ===


def self_close():
    yield current.close()


current = self_close()
try:
    next(current)
    assert False, 'expected ValueError'
except ValueError as exc:
    assert str(exc) == 'generator already executing'
