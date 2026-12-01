# /// monty
# mount-fs = true
# ///
import asyncio
import contextlib
from contextlib import (
    AbstractContextManager,
    ContextDecorator,
    ExitStack,
    aclosing,
    chdir,
    closing,
    contextmanager,
    nullcontext,
    suppress,
)
from io import StringIO
from pathlib import Path

assert contextlib.ExitStack is ExitStack

# === nullcontext, closing and suppress ===
value = []
with nullcontext() as empty, nullcontext(enter_result=value) as result:
    assert empty is None
    assert result is value

try:
    with closing(StringIO('hello')) as file:
        assert file.read() == 'hello'
        raise ValueError('body')
except ValueError as exc:
    assert str(exc) == 'body'
assert file.closed is True

with suppress(LookupError, ValueError):
    raise KeyError('suppressed')
try:
    with suppress(ValueError):
        raise TypeError('not suppressed')
except TypeError as exc:
    assert str(exc) == 'not suppressed'
else:
    assert False, 'expected TypeError'

# === A generator context manager receives the exception from the body ===
log = []
body_error = ValueError('from with body')


@contextmanager
def temporary(token):
    log.append('enter')
    try:
        yield token
    except ValueError as exc:
        assert exc is body_error
    finally:
        log.append('cleanup')


with temporary(value) as result:
    assert result is value
    raise body_error
assert log == ['enter', 'cleanup']

log.clear()
stop = StopIteration('from with body')
try:
    with temporary(value):
        raise stop
except StopIteration as exc:
    assert exc is stop
else:
    assert False, 'expected StopIteration from the body'
assert log == ['enter', 'cleanup']

# === A decorated function gets a new generator on every call ===
log.clear()


@temporary(value)
def wrapped(arg):
    return arg


assert wrapped(1) == 1
assert wrapped(2) == 2
assert log == ['enter', 'cleanup', 'enter', 'cleanup']

# === A generator that yields twice still cleans up ===
log.clear()


@contextmanager
def too_many_yields():
    try:
        try:
            yield
        except ValueError:
            pass
        yield
    finally:
        log.append('cleanup')


for error, message in [(None, "generator didn't stop"), (body_error, "generator didn't stop after throw()")]:
    try:
        with too_many_yields():
            if error is not None:
                raise error
    except RuntimeError as exc:
        assert str(exc) == message
    else:
        assert False, 'expected RuntimeError'
assert log == ['cleanup', 'cleanup']

# === ExitStack registers callbacks in reverse order and can suppress exceptions ===
log.clear()
body_error = ValueError('body')


def record(prefix, *, suffix):
    log.append(prefix + suffix)
    return True


def on_exit(exc_type, exc, tb):
    log.append('exit')
    assert exc_type is ValueError
    assert exc is body_error
    return True


with ExitStack() as stack:
    assert stack.callback(record, 'first', suffix=' callback') is record
    assert stack.push(on_exit) is on_exit
    assert stack.callback(record, 'last', suffix=' callback') is record
    assert stack.enter_context(nullcontext(value)) is value
    raise body_error
assert log == ['last callback', 'exit', 'first callback']

# === A failing callback does not skip pending cleanup ===
log.clear()
cleanup_error = RuntimeError('cleanup')


def fail():
    raise cleanup_error


try:
    with ExitStack() as stack:
        stack.callback(record, 'first', suffix=' callback')
        stack.callback(fail)
except RuntimeError as exc:
    assert exc is cleanup_error
else:
    assert False, 'expected RuntimeError'
assert log == ['first callback']

# === pop_all transfers the registered exits ===
with ExitStack() as stack:
    file = stack.enter_context(closing(StringIO()))
    manager = suppress(ValueError)
    assert stack.push(manager) is manager
    transferred = stack.pop_all()
assert file.closed is False
transferred.close()
assert file.closed is True


# === ContextDecorator is reusable, and the base class provides __enter__ ===
class Around(AbstractContextManager, ContextDecorator):
    def __exit__(self, exc_type, exc, tb):
        log.append('exit')


manager = Around()
with manager as entered:
    assert entered is manager
log.clear()


@manager
def decorated(x, *, y):
    log.append(x)
    return y


assert decorated(1, y=2) == 2
assert decorated(3, y=4) == 4
assert log == [1, 'exit', 3, 'exit']

# === chdir restores the working directory after an exception ===
original = Path.cwd()
try:
    with chdir(root / 'subdir') as entered:
        assert entered is None
        assert Path.cwd().resolve() == (root / 'subdir').resolve()
        raise ValueError('leaving directory')
except ValueError as exc:
    assert str(exc) == 'leaving directory'
assert Path.cwd() == original


# === Async protocol methods can be awaited directly ===
class AsyncResource:
    async def aclose(self):
        log.append('aclose')


async def check_async_methods():
    resource = AsyncResource()
    async_manager = aclosing(resource)
    assert await async_manager.__aenter__() is resource
    await async_manager.__aexit__(None, None, None)
    assert log[-1] == 'aclose'
    assert await nullcontext(value).__aenter__() is value


asyncio.run(check_async_methods())
