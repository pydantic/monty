# === raise ... from sets __cause__ and __suppress_context__ ===
try:
    raise ValueError('a') from KeyError('k')
except ValueError as e:
    assert repr(e.__cause__) == "KeyError('k')"
    assert e.__context__ is None
    assert e.__suppress_context__ is True

# `from None` suppresses the context without a cause
try:
    try:
        raise KeyError('k')
    except KeyError:
        raise ValueError('b') from None
except ValueError as e:
    assert e.__cause__ is None
    assert repr(e.__context__) == "KeyError('k')"
    assert e.__suppress_context__ is True

# a bare class as the cause is instantiated
try:
    raise ValueError('c') from KeyError
except ValueError as e:
    assert repr(e.__cause__) == 'KeyError()'
    assert e.__suppress_context__ is True

# a bare class as the exception is instantiated too
try:
    raise ValueError from None
except ValueError as e:
    assert e.args == ()
    assert e.__cause__ is None
    assert e.__suppress_context__ is True

# the cause keeps its identity
_cause = KeyError('k')
try:
    raise ValueError('d') from _cause
except ValueError as e:
    assert e.__cause__ is _cause

# so does the raised instance
_err = ValueError('e')
try:
    raise _err from _cause
except ValueError as e:
    assert e is _err
    assert _err.__cause__ is _cause

# raising the same instance again replaces its cause
try:
    raise _err from KeyError('other')
except ValueError as e:
    assert repr(e.__cause__) == "KeyError('other')"
try:
    raise _err from None
except ValueError as e:
    assert e.__cause__ is None
    assert e.__suppress_context__ is True

# === __context__ is the exception being handled ===
try:
    try:
        raise KeyError('k')
    except KeyError:
        raise ValueError('f')
except ValueError as e:
    assert e.__cause__ is None
    assert repr(e.__context__) == "KeyError('k')"
    assert e.__suppress_context__ is False

# `from` records both
try:
    try:
        raise KeyError('k')
    except KeyError as k:
        raise ValueError('g') from k
except ValueError as e:
    assert repr(e.__cause__) == "KeyError('k')"
    assert e.__context__ is e.__cause__
    assert e.__suppress_context__ is True

# exceptions raised by builtins inside a handler get a context too
try:
    try:
        raise KeyError('k')
    except KeyError:
        1 / 0
except ZeroDivisionError as e:
    assert repr(e.__context__) == "KeyError('k')"

# the innermost handled exception is the context
try:
    try:
        raise KeyError('k')
    except KeyError:
        try:
            raise TypeError('t')
        except TypeError:
            raise ValueError('h')
except ValueError as e:
    assert repr(e.__context__) == "TypeError('t')"
    assert repr(e.__context__.__context__) == "KeyError('k')"

# a finished handler is no longer context
try:
    try:
        raise KeyError('k')
    except KeyError:
        pass
    raise ValueError('i')
except ValueError as e:
    assert e.__context__ is None

# a bare re-raise of the handled exception does not chain it to itself
try:
    try:
        raise KeyError('k')
    except KeyError:
        raise
except KeyError as e:
    assert e.__context__ is None
try:
    try:
        raise KeyError('k')
    except KeyError as k:
        raise k
except KeyError as e:
    assert e.__context__ is None

# a context link that would loop is cut, as CPython cuts it
_e1 = ValueError('e1')
_e2 = ValueError('e2')
try:
    try:
        raise _e1
    except ValueError:
        try:
            raise _e2
        except ValueError:
            pass
except ValueError:
    pass
assert _e2.__context__ is _e1
try:
    try:
        raise _e2
    except ValueError:
        raise _e1
except ValueError as e:
    assert e is _e1
    assert _e1.__context__ is _e2
    assert _e2.__context__ is None


# context is attached across function calls
def _fail():
    raise TypeError('inner')


try:
    try:
        raise KeyError('k')
    except KeyError:
        _fail()
except TypeError as e:
    assert repr(e.__context__) == "KeyError('k')"

# === a fresh exception has an empty chain ===
_fresh = ValueError('x')
assert _fresh.__cause__ is None
assert _fresh.__context__ is None
assert _fresh.__suppress_context__ is False

# === the cause and exception are validated in CPython's order ===
for _call, _msg in [
    (lambda: exec("raise ValueError('x') from 5"), 'exception causes must derive from BaseException'),
    (lambda: exec("raise ValueError('x') from 'y'"), 'exception causes must derive from BaseException'),
    (lambda: exec("raise ValueError('x') from int"), 'exception causes must derive from BaseException'),
    (lambda: exec("raise 5 from ValueError('x')"), 'exceptions must derive from BaseException'),
]:
    try:
        _call()
        assert False, 'expected TypeError'
    except TypeError as e:
        assert str(e) == _msg
        assert e.__cause__ is None
        assert e.__suppress_context__ is False

# === builtins implemented in Python behave like CPython's C code ===
import functools

try:
    raise KeyError('outer')
except KeyError:
    try:
        functools.reduce(lambda a, b: a, [])
    except TypeError as e:
        assert e.__suppress_context__ is False
        assert e.__cause__ is None
        assert repr(e.__context__) == "KeyError('outer')"
try:
    functools.reduce(lambda a, b: a, [])
except TypeError as e:
    assert e.__suppress_context__ is False
    assert e.__context__ is None


# === `__exit__` raising keeps the body's exception as context ===
class _Exit:
    def __enter__(self):
        return self

    def __exit__(self, typ, val, tb):
        raise ValueError('exit')


try:
    with _Exit():
        raise KeyError('body')
except ValueError as e:
    assert repr(e.__context__) == "KeyError('body')"


# === an exception crossing a synchronous call boundary ===
def _plain(x):
    raise ValueError('plain')


try:
    sorted([1, 2], key=_plain)
except ValueError as e:
    assert e.__context__ is None


def _after_handler(x):
    try:
        raise KeyError('k')
    except KeyError:
        pass
    raise ValueError('after')


try:
    sorted([1, 2], key=_after_handler)
except ValueError as e:
    assert e.__context__ is None


# the handler the callee was in when it raised does not leak into the caller
def _in_handler(x):
    try:
        raise KeyError('k')
    except KeyError:
        raise ValueError('in handler')


try:
    sorted([1, 2], key=_in_handler)
except ValueError as e:
    assert not isinstance(e.__context__, ValueError), 'context must not be a copy of the raised exception'
try:
    raise TypeError('later')
except TypeError as e:
    assert e.__context__ is None


# === raising while the handled exception's context chain is already a cycle ===
# From CPython's `test_no_hang_on_context_chain_cycle1` to `3` (bpo-25782).
try:
    try:
        raise ValueError(1)
    except ValueError as ex:
        ex.__context__ = ex
        raise TypeError(2)
except TypeError as e:
    assert isinstance(e.__context__, ValueError)
    assert e.__context__.__context__ is e.__context__


# the raised exception is on the cycle: C -> B -> A -> C
try:
    try:
        raise KeyError('a')
    except KeyError as _a:
        a = _a
        try:
            raise ValueError('b')
        except ValueError as _b:
            b = _b
            try:
                raise TypeError('c')
            except TypeError as _c:
                c = _c
                a.__context__ = c
                raise c
except TypeError as e:
    assert e is c
    assert c.__context__ is b
    assert b.__context__ is a
    assert a.__context__ is c


# raising a link of the cycle cuts the chain just before it: 0 -> 1 -> 2 -> 3 -> 4 -> 2
chain = [ValueError(i) for i in range(5)]
for outer, inner in zip(chain, chain[1:]):
    outer.__context__ = inner
chain[4].__context__ = chain[2]
try:
    try:
        raise chain[0]
    except ValueError:
        raise chain[2]
except ValueError as e:
    assert e is chain[2]
    assert e.__context__ is chain[0]
    assert chain[1].__context__ is None
    assert chain[4].__context__ is e


# the cycle starts further down the chain: E -> D -> C -> B -> A -> C
try:
    try:
        raise KeyError('a')
    except KeyError as _a:
        a = _a
        try:
            raise ValueError('b')
        except ValueError as _b:
            b = _b
            try:
                raise TypeError('c')
            except TypeError as _c:
                c = _c
                a.__context__ = c
                try:
                    raise IndexError('d')
                except IndexError as _d:
                    d = _d
                    raise RuntimeError('e')
except RuntimeError as e:
    assert e.__context__ is d
    assert d.__context__ is c
    assert c.__context__ is b
    assert b.__context__ is a
    assert a.__context__ is c
