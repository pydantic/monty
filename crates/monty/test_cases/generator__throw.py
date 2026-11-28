# === raise at the paused yield ===


def catcher():
    try:
        yield 'first'
    except ValueError as exc:
        return ('caught', str(exc))


g = catcher()
assert next(g) == 'first'
try:
    g.throw(ValueError('boom'))
    assert False, 'expected StopIteration'
except StopIteration as exc:
    assert exc.value == ('caught', 'boom')

# === the thrown exception reaches the caller when nothing handles it ===
events = []


def unguarded():
    try:
        yield 1
        yield 2
    finally:
        events.append('finally')


u = unguarded()
assert next(u) == 1
try:
    u.throw(KeyError('k'))
    assert False, 'expected KeyError'
except KeyError as exc:
    assert str(exc) == "'k'"
assert events == ['finally']
assert next(u, 'end') == 'end'

# === a class instantiates the exception with no message ===


def echo():
    try:
        yield 1
    except ValueError as exc:
        return exc.args


e = echo()
next(e)
try:
    e.throw(ValueError)
    assert False, 'expected StopIteration'
except StopIteration as exc:
    assert exc.value == ()

# === an instance keeps its identity ===


def rethrow():
    try:
        yield 1
    except ValueError as exc:
        return exc


r = rethrow()
next(r)
payload = ValueError('same')
try:
    r.throw(payload)
    assert False, 'expected StopIteration'
except StopIteration as exc:
    assert exc.value is payload

# === a finished generator raises the exception in the caller ===
exhausted = catchered = None


def done():
    yield 1


exhausted = done()
next(exhausted)
next(exhausted, None)
try:
    exhausted.throw(ValueError('after'))
    assert False, 'expected ValueError'
except ValueError as exc:
    assert str(exc) == 'after'

# === a generator that never started closes and passes it on ===


def never():
    yield 1


n = never()
try:
    n.throw(ValueError('early'))
    assert False, 'expected ValueError'
except ValueError as exc:
    assert str(exc) == 'early'
assert next(n, 'end') == 'end'

# === a running generator cannot be thrown into ===


def self_throw():
    yield current.throw(ValueError('self'))


current = self_throw()
try:
    next(current)
    assert False, 'expected ValueError'
except ValueError as exc:
    assert str(exc) == 'generator already executing'

# === throw reaches a yield from delegate ===


def leaf():
    try:
        yield 1
    except ValueError as exc:
        return ('leaf caught', str(exc))


def delegating():
    got = yield from leaf()
    return got


d = delegating()
next(d)
try:
    d.throw(ValueError('deep'))
    assert False, 'expected StopIteration'
except StopIteration as exc:
    assert exc.value == ('leaf caught', 'deep')

# === the delegate's handler may yield, and that value is the throw's result ===


def yielding_handler():
    try:
        yield 1
    except ValueError as exc:
        yield ('handled', str(exc))


def wrapper():
    yield from yielding_handler()


w = wrapper()
next(w)
assert w.throw(ValueError('mid')) == ('handled', 'mid')
assert next(w, 'end') == 'end'

# === an outer handler catches what the delegate lets escape ===


def bare_leaf():
    yield 1


def catching():
    try:
        yield from bare_leaf()
    except KeyError as exc:
        yield ('outer caught', str(exc))


c = catching()
next(c)
assert c.throw(KeyError('k')) == ('outer caught', "'k'")


def bare_middle():
    yield 1


def outer_finally():
    try:
        yield from bare_middle()
    finally:
        throw_order.append('finally')


throw_order = []
f = outer_finally()
next(f)
try:
    f.throw(KeyError('k'))
    assert False, 'expected KeyError'
except KeyError:
    pass
assert throw_order == ['finally']
