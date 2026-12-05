from __future__ import annotations

import asyncio
import subprocess
import sys
from collections.abc import Awaitable
from pathlib import Path

import pytest
from inline_snapshot import snapshot

from pydantic_monty import AsyncMonty

_WAIT_FOR_CLOSED_ADMISSION = """
def wait_for_closed_admission():
    import time

    deadline = time.monotonic() + 5
    while time.monotonic() < deadline:
        try:
            AsyncMonty().__aenter__().close()
        except RuntimeError as error:
            assert 'Monty async runtime is shutting down' in str(error)
            return
        time.sleep(.001)
    raise AssertionError('shutdown did not close admission')

"""


def test_asyncio_wake_finishes_before_interpreter_shutdown():
    result = subprocess.run(
        [
            sys.executable,
            '-X',
            'faulthandler',
            '-c',
            _WAIT_FOR_CLOSED_ADMISSION
            + """
import atexit
import asyncio
import contextlib
import threading

entered = threading.Event()
release = threading.Event()
finished = threading.Event()
atexit.register(lambda: print('drained' if finished.is_set() else 'pending', flush=True))

from pydantic_monty import AsyncMonty

async def main():
    loop = asyncio.get_running_loop()
    loop_thread = threading.get_ident()
    original_write = loop._write_to_self
    pool = AsyncMonty()
    await pool.__aenter__()
    session = await pool.checkout().__aenter__()

    def delayed_write():
        original_write()
        if threading.get_ident() != loop_thread:
            entered.set()
            assert release.wait(10)
            finished.set()

    loop._write_to_self = delayed_write
    operation = asyncio.create_task(session.feed_run('1 + 1'))
    async with asyncio.timeout(5):
        while not entered.is_set():
            await asyncio.sleep(.001)
    operation.cancel()
    with contextlib.suppress(asyncio.CancelledError):
        await operation

asyncio.run(main())

closing = threading.Event()

def release_during_drain():
    try:
        assert closing.wait(10)
        wait_for_closed_admission()
    finally:
        release.set()

# Run just before Monty's exit hook. The observer registered before import runs after it.
threading.Thread(target=release_during_drain, daemon=True).start()
atexit.register(closing.set)
""",
        ],
        capture_output=True,
        text=True,
        timeout=30,
    )
    assert result.returncode == snapshot(0), result.stderr
    assert result.stdout == snapshot('drained\n'), result.stderr


@pytest.mark.parametrize('callback_kind', ['metadata', 'metrics'])
def test_shutdown_waits_for_background_pool_callback(callback_kind: str):
    result = subprocess.run(
        [
            sys.executable,
            '-X',
            'faulthandler',
            '-c',
            _WAIT_FOR_CLOSED_ADMISSION
            + """
import atexit
import asyncio
import os
import sys
import threading

# Leave a Tokio thread free to drive pool close while the callback is blocked.
os.environ['TOKIO_WORKER_THREADS'] = '2'

entered = threading.Event()
release = threading.Event()
finished = threading.Event()
exiting = threading.Event()
observed = threading.Event()
armed = threading.Event()
loop_thread = threading.get_ident()

def observe():
    print('drained' if finished.is_set() else 'pending', flush=True)
    observed.set()
    release.set()
    assert finished.wait(5)

atexit.register(observe)
from pydantic_monty import AsyncMonty, AsyncMontyRemote, instrument_telemetry

def block_callback():
    assert threading.get_ident() != loop_thread
    entered.set()
    assert release.wait(10)
    finished.set()
    return {}

class Instrument:
    def __init__(self, name):
        self.name = name

    def add(self, value, attributes, **kwargs):
        if (
            self.name == 'monty.pool.workers.idle'
            and value > 0
            and armed.is_set()
            and threading.get_ident() != loop_thread
            and not entered.is_set()
        ):
            block_callback()

    record = add

class Meter:
    def create_counter(self, name, unit, description):
        return Instrument(name)

    create_up_down_counter = create_histogram = create_counter

async def wait_for_callback():
    async with asyncio.timeout(5):
        while not entered.is_set():
            await asyncio.sleep(.001)

async def main():
    if sys.argv[1] == 'metadata':
        async with AsyncMontyRemote(
            'http://127.0.0.1:1', metadata=block_callback, pre_warm=1, pre_warm_wait=False,
        ):
            await wait_for_callback()
    else:
        instrument_telemetry(meter=Meter())
        async with AsyncMonty(pre_warm=1, max_processes=2) as pool:
            armed.set()
            async with pool.checkout():
                await wait_for_callback()

asyncio.run(main())
assert not finished.is_set()

def release_during_drain():
    try:
        assert exiting.wait(10)
        wait_for_closed_admission()
        observed.wait(.5)
    finally:
        release.set()

threading.Thread(target=release_during_drain, daemon=True).start()
atexit.register(exiting.set)
""",
            callback_kind,
        ],
        capture_output=True,
        text=True,
        timeout=30,
    )
    assert result.returncode == snapshot(0), result.stderr
    assert result.stdout == snapshot('drained\n'), result.stderr
    assert result.stderr == snapshot('')


@pytest.mark.parametrize(
    'operation',
    [
        'checkout',
        'checkout_error',
        'feed_run',
        'feed_start',
        'resume',
        'install_dependencies',
        'load_session',
        'load_snapshot',
    ],
)
def test_shutdown_waits_for_async_call_preparation(operation: str):
    result = subprocess.run(
        [
            sys.executable,
            '-X',
            'faulthandler',
            '-c',
            _WAIT_FOR_CLOSED_ADMISSION
            + """
import atexit
import asyncio
import sys
import threading

kind = sys.argv[1]
entered = threading.Event()
release = threading.Event()
returned = threading.Event()
prepared = threading.Event()
exiting = threading.Event()
observed = threading.Event()
outcome = []

def observe():
    drained = returned.is_set()
    observed.set()
    release.set()
    assert prepared.wait(5)
    print('drained' if drained else 'pending', outcome[0], flush=True)

atexit.register(observe)
from pydantic_monty import AsyncMonty, AsyncMontyRemote, ClassInstance

def pause():
    entered.set()
    assert release.wait(10)
    returned.set()

def metadata():
    pause()
    if kind == 'checkout_error':
        raise ValueError('preparation failed')
    return {}

class Item:
    @property
    def label(self):
        pause()
        return 'label'

class Sequence(list):
    def __iter__(self):
        pause()
        return super().__iter__()

async def setup():
    if kind.startswith('checkout'):
        pool = AsyncMontyRemote('http://127.0.0.1:1', metadata=metadata)
        await pool.__aenter__()
        return pool, pool.checkout(), None
    pool = AsyncMonty()
    await pool.__aenter__()
    session = await pool.checkout().__aenter__()
    pending = await session.feed_start('missing') if kind == 'resume' else None
    return pool, session, pending

pool, session, pending = asyncio.run(setup())

def prepare():
    try:
        if kind.startswith('checkout'):
            operation = session.__aenter__()
        elif kind in {'install_dependencies', 'load_session', 'load_snapshot'}:
            operation = getattr(session, kind)(Sequence())
        else:
            value = ClassInstance(Item(), eager_attrs=['label'])
            if kind == 'resume':
                operation = pending.resume(value=value)
            else:
                operation = getattr(session, kind)('value', inputs={'value': value})
    except Exception as error:
        outcome.append(str(error))
    else:
        operation.close()
        outcome.append('returned a coroutine')
    finally:
        prepared.set()

def release_during_drain():
    try:
        assert exiting.wait(10)
        wait_for_closed_admission()
        observed.wait(.5)
    finally:
        release.set()

threading.Thread(target=prepare, daemon=True).start()
assert entered.wait(5)
threading.Thread(target=release_during_drain, daemon=True).start()
atexit.register(exiting.set)
""",
            operation,
        ],
        capture_output=True,
        text=True,
        timeout=30,
    )
    assert result.returncode == snapshot(0), result.stderr
    if operation == 'checkout_error':
        assert result.stdout == snapshot('drained preparation failed\n'), result.stderr
    else:
        assert result.stdout == snapshot('drained Monty async runtime is shutting down\n'), result.stderr
    assert result.stderr == snapshot('')


@pytest.mark.parametrize('refill', ['queued', 'retry'])
def test_shutdown_blocks_late_pre_warm_metadata(refill: str):
    result = subprocess.run(
        [
            sys.executable,
            '-X',
            'faulthandler',
            '-c',
            _WAIT_FOR_CLOSED_ADMISSION
            + """
import atexit
import asyncio
import os
import sys
import threading

# Keep the second pool's refill queued behind the first callback.
os.environ['TOKIO_WORKER_THREADS'] = '1'
kind = sys.argv[1]
entered = threading.Event()
release = threading.Event()
returned = threading.Event()
exiting = threading.Event()
late_call = threading.Event()

def observe():
    assert returned.wait(5)
    print('late callback' if late_call.wait(1) else 'blocked', flush=True)

atexit.register(observe)
from pydantic_monty import AsyncMonty, AsyncMontyRemote

def queued_metadata():
    late_call.set()
    return {}

def first_metadata():
    if entered.is_set():
        return queued_metadata()
    entered.set()
    assert release.wait(10)
    returned.set()
    raise ValueError('first pre-warm failed')

url = 'http://127.0.0.1:1'
first = AsyncMontyRemote(url, metadata=first_metadata, pre_warm=1, pre_warm_wait=False)

async def wait_for_first_callback():
    async with asyncio.timeout(5):
        while not entered.is_set():
            await asyncio.sleep(.001)

async def main():
    if kind == 'queued':
        async with first:
            await wait_for_first_callback()
            async with AsyncMontyRemote(url, metadata=queued_metadata, pre_warm=1, pre_warm_wait=False):
                assert not late_call.is_set()
    else:
        # Keep the pool open so the failed refill can schedule a retry.
        await first.__aenter__()
        await wait_for_first_callback()

asyncio.run(main())

def release_when_closed():
    try:
        assert exiting.wait(10)
        wait_for_closed_admission()
    finally:
        release.set()

threading.Thread(target=release_when_closed, daemon=True).start()
atexit.register(exiting.set)
""",
            refill,
        ],
        capture_output=True,
        text=True,
        timeout=30,
    )
    assert result.returncode == snapshot(0), result.stderr
    assert result.stdout == snapshot('blocked\n'), result.stderr
    assert result.stderr == snapshot('')


def test_shutdown_rejects_snapshot_resume_before_converting_value():
    result = subprocess.run(
        [
            sys.executable,
            '-X',
            'faulthandler',
            '-c',
            """
import atexit
import asyncio
import gc
import weakref

from pytest import raises

getter_calls = 0

class Item:
    @property
    def label(self):
        global getter_calls
        getter_calls += 1
        return 'label'

def try_resume():
    item = Item()
    reference = weakref.ref(item)
    with raises(RuntimeError, match='Monty async runtime is shutting down'):
        pending.resume(value=ClassInstance(item, eager_attrs=['label']))
    del item
    gc.collect()
    print(getter_calls, reference() is None, flush=True)

atexit.register(try_resume)
from pydantic_monty import AsyncMonty, ClassInstance

async def prepare():
    async with AsyncMonty() as pool:
        async with pool.checkout() as session:
            return await session.feed_start('missing')

pending = asyncio.run(prepare())
""",
        ],
        capture_output=True,
        text=True,
        timeout=30,
    )
    assert result.returncode == snapshot(0), result.stderr
    assert result.stdout == snapshot('0 True\n'), result.stderr
    assert result.stderr == snapshot('')


def test_late_exit_callback_rejects_new_and_previously_created_operations():
    result = subprocess.run(
        [
            sys.executable,
            '-X',
            'faulthandler',
            '-c',
            """
import atexit
import asyncio

from pytest import raises

async def run():
    async with pool:
        async with pool.checkout() as session:
            assert await session.feed_run('1 + 1') == 2
            return session

class Sequence(list):
    def __iter__(self):
        raise AssertionError("shutdown rejection iterated the argument")

def late_callback():
    async def check():
        message = 'Monty async runtime is shutting down'
        with raises(RuntimeError, match=message):
            AsyncMonty().__aenter__()
        with raises(RuntimeError, match=message):
            pool.__aexit__(None, None, None)
        with raises(RuntimeError, match=message):
            await pending
        for method in (session.install_dependencies, session.load_session, session.load_snapshot):
            with raises(RuntimeError, match=message):
                method(Sequence())

    asyncio.run(check())
    print('rejected', flush=True)

# Runs after the extension's drain hook because atexit uses reverse order.
atexit.register(late_callback)
from pydantic_monty import AsyncMonty
pool = AsyncMonty()
session = asyncio.run(run())
pending = pool.__aenter__()
""",
        ],
        capture_output=True,
        text=True,
        timeout=60,
    )
    assert result.returncode == snapshot(0), result.stderr
    assert result.stdout == snapshot('rejected\n'), result.stderr


@pytest.mark.parametrize('deferred', [False, True])
def test_shutdown_cancels_pending_async_operation(deferred: bool):
    result = subprocess.run(
        [
            sys.executable,
            '-X',
            'faulthandler',
            '-c',
            """
import atexit
import asyncio
import sys
import weakref

# This observer runs after the extension's drain and before Python finalization.
atexit.register(lambda: print('released' if reference() is None else 'retained', flush=True))
from pydantic_monty import AsyncMonty, ClassInstance

class Sink:
    def __call__(self, stream, text):
        pass

    def __del__(self):
        try:
            AsyncMonty().__aenter__()
        except RuntimeError as error:
            assert 'Monty async runtime is shutting down' in str(error)
            print('reentrant rejected', flush=True)

loop = asyncio.new_event_loop()
asyncio.set_event_loop(loop)
started = asyncio.Event()
expected = 2 if sys.argv[1] == 'True' else 1
calls = 0

async def wait_forever():
    global calls
    calls += 1
    if calls == expected:
        started.set()
    await asyncio.Event().wait()

async def setup():
    pool = AsyncMonty()
    await pool.__aenter__()
    session = await pool.checkout().__aenter__()
    sink = Sink()
    reference = weakref.ref(sink)
    operation = asyncio.ensure_future(session.feed_run(
        'import asyncio; await asyncio.gather(wait_forever(), wait_forever())' if expected == 2 else 'await wait_forever()',
        inputs={'value': ClassInstance(sink)},
        external_lookup={'wait_forever': wait_forever},
        print_callback=sink,
    ))
    del sink
    await started.wait()
    assert reference() is not None
    return pool, operation, reference

# Leave the operation pending with the loop stopped so shutdown must release
# its protocol future without polling the host callback again.
pool, operation, reference = loop.run_until_complete(setup())
print('pending', flush=True)
""",
            str(deferred),
        ],
        capture_output=True,
        text=True,
        timeout=60,
    )
    assert result.returncode == snapshot(0), result.stderr
    assert result.stdout == snapshot('pending\nreentrant rejected\nreleased\n'), result.stderr


def test_first_import_from_exit_handler_drains_pending_callback():
    result = subprocess.run(
        [
            sys.executable,
            '-X',
            'faulthandler',
            '-c',
            """
import atexit
import sys

@atexit.register
def late_import():
    global pool, operation, loop
    import asyncio
    from pydantic_monty import AsyncMonty

    class Sink:
        def __call__(self, stream, text):
            pass
        def __del__(self):
            print('released' if not sys.is_finalizing() else 'released too late', flush=True)

    loop = asyncio.new_event_loop()
    asyncio.set_event_loop(loop)
    started = asyncio.Event()
    async def wait_forever():
        started.set()
        await asyncio.Event().wait()
    async def setup():
        pool = AsyncMonty()
        await pool.__aenter__()
        session = await pool.checkout().__aenter__()
        operation = asyncio.ensure_future(session.feed_run(
            'await wait_forever()',
            external_lookup={'wait_forever': wait_forever},
            print_callback=Sink(),
        ))
        await started.wait()
        return pool, operation
    pool, operation = loop.run_until_complete(setup())
    print('late import pending', flush=True)
""",
        ],
        capture_output=True,
        text=True,
        timeout=30,
    )
    assert result.returncode == snapshot(0), result.stderr
    assert result.stdout == snapshot('late import pending\nreleased\n'), result.stderr
    assert 'PanicException' not in result.stderr


@pytest.mark.skipif(
    sys.platform == 'win32' or sys.version_info < (3, 14),
    reason='requires Python 3.14 multiprocessing fork exit handlers',
)
@pytest.mark.parametrize('start_method', ['fork', 'forkserver'])
def test_multiprocessing_child_can_use_and_drain_monty(tmp_path: Path, start_method: str):
    script = tmp_path / 'monty_child.py'
    script.write_text(
        """
import atexit
import asyncio
import multiprocessing
import sys
import weakref

from pydantic_monty import AsyncMonty

def child():
    pending = None

    @atexit.register
    def observe():
        if pending is not None:
            _, reference = pending
            print('drained' if reference() is None else 'retained', flush=True)

    class Sink:
        def __call__(self, stream, text):
            pass

    async def setup():
        pool = await AsyncMonty().__aenter__()
        session = await pool.checkout().__aenter__()
        assert await session.feed_run('6 * 7') == 42
        started = asyncio.Event()

        async def wait_forever():
            started.set()
            await asyncio.Event().wait()

        sink = Sink()
        reference = weakref.ref(sink)
        operation = asyncio.create_task(session.feed_run(
            'await wait_forever()',
            external_lookup={'wait_forever': wait_forever},
            print_callback=sink,
        ))
        del sink
        await started.wait()
        assert reference() is not None
        return operation, reference

    loop = asyncio.new_event_loop()
    asyncio.set_event_loop(loop)
    pending = loop.run_until_complete(setup())

if __name__ == '__main__':
    process = multiprocessing.get_context(sys.argv[1]).Process(target=child)
    process.start()
    process.join(15)
    if process.is_alive():
        process.kill()
        process.join()
        raise AssertionError('Monty child hung')
    assert process.exitcode == 0, process.exitcode
""",
        encoding='utf-8',
    )
    result = subprocess.run(
        [sys.executable, '-X', 'faulthandler', str(script), start_method],
        capture_output=True,
        text=True,
        timeout=30,
    )
    assert result.returncode == snapshot(0), result.stderr
    assert result.stdout == snapshot('drained\n'), result.stderr
    assert 'PanicException' not in result.stderr


@pytest.mark.skipif(sys.platform == 'win32', reason='os.fork is unavailable on Windows')
@pytest.mark.parametrize('api', ['sync', 'async'])
def test_child_dropping_inherited_sessions_preserves_parent_workers(api: str):
    result = subprocess.run(
        [
            sys.executable,
            '-c',
            """
import asyncio
import os
import signal
import sys

from pydantic_monty import AsyncMonty, Monty

sync = sys.argv[1] == 'sync'
def enter(manager):
    return manager.__enter__() if sync else asyncio.run(manager.__aenter__())

def leave(manager):
    if sync:
        manager.__exit__(None, None, None)
    else:
        asyncio.run(manager.__aexit__(None, None, None))

def feed(session, code):
    result = session.feed_run(code)
    return result if sync else asyncio.run(result)

pool = enter((Monty if sync else AsyncMonty)(min_processes=2, max_processes=2, request_timeout=5))
live = enter(pool.checkout())
assert feed(live, 'value = 42') is None
idle = enter(pool.checkout())
idle_pid = idle.worker_pid
leave(idle)
del idle

child = os.fork()
if child == 0:
    signal.alarm(8)
    del live, pool
    sys.exit(0)

assert os.waitstatus_to_exitcode(os.waitpid(child, 0)[1]) == 0
assert feed(live, 'value') == 42
idle = enter(pool.checkout())
assert idle.worker_pid == idle_pid
assert feed(idle, '6 * 7') == 42
leave(idle)
leave(live)
leave(pool)
""",
            api,
        ],
        capture_output=True,
        text=True,
        timeout=30,
    )
    assert result.returncode == snapshot(0), result.stderr


@pytest.mark.skipif(sys.platform == 'win32', reason='os.fork is unavailable on Windows')
@pytest.mark.parametrize('parent_used_monty', [False, True])
def test_first_async_use_in_a_fork_child(parent_used_monty: bool):
    result = subprocess.run(
        [
            sys.executable,
            '-X',
            'faulthandler',
            '-c',
            """
import asyncio
import os
import signal
import sys

from pytest import raises

from pydantic_monty import AsyncMonty, Monty

parent_used_monty = sys.argv[1] == 'True'
if parent_used_monty:
    with Monty() as pool:
        with pool.checkout() as session:
            assert session.feed_run('6 * 7') == 42

async def run():
    async with AsyncMonty() as pool:
        async with pool.checkout() as session:
            return await session.feed_run('6 * 7')

pid = os.fork()
if pid == 0:
    signal.alarm(5)
    if parent_used_monty:
        with raises(RuntimeError, match='Monty async runtime cannot be reused after fork'):
            asyncio.run(run())
        print('child rejected')
    else:
        print(asyncio.run(run()))
    sys.exit(0)

assert os.waitstatus_to_exitcode(os.waitpid(pid, 0)[1]) == 0
""",
            str(parent_used_monty),
        ],
        capture_output=True,
        text=True,
        timeout=30,
    )
    assert result.returncode == snapshot(0), result.stderr
    if parent_used_monty:
        assert result.stdout == snapshot('child rejected\n'), result.stderr
    else:
        assert result.stdout == snapshot('42\n'), result.stderr


@pytest.mark.skipif(sys.platform == 'win32', reason='os.fork is unavailable on Windows')
@pytest.mark.parametrize('unstarted', [True, False])
def test_fork_child_rejects_async_reuse_and_exits(unstarted: bool):
    result = subprocess.run(
        [
            sys.executable,
            '-X',
            'faulthandler',
            '-c',
            """
import asyncio
import os
import selectors
import signal
import sys
import time
from pydantic_monty import AsyncMonty

unstarted = sys.argv[1] == 'True'
host_task = None

async def pending_callback():
    global host_task
    host_task = asyncio.current_task()
    await asyncio.Event().wait()

async def setup():
    pool = AsyncMonty()
    await pool.__aenter__()
    session = await pool.checkout().__aenter__()
    operation = asyncio.ensure_future(session.feed_run(
        'await pending_callback()', external_lookup={'pending_callback': pending_callback},
    ))
    while host_task is None:
        await asyncio.sleep(0)
    return pool, session, operation

if unstarted:
    operation = AsyncMonty().__aenter__()
else:
    # macOS closes inherited kqueues in the fork child.
    loop = asyncio.SelectorEventLoop(selectors.SelectSelector())
    asyncio.set_event_loop(loop)
    pool, session, operation = loop.run_until_complete(setup())

pid = os.fork()
if pid == 0:
    async def try_reuse():
        try:
            AsyncMonty().__aenter__()
        except RuntimeError as error:
            assert 'cannot be reused after fork' in str(error)
            if not unstarted:
                try:
                    pool.__aexit__(None, None, None)
                except RuntimeError as close_error:
                    assert 'cannot be reused after fork' in str(close_error)
                else:
                    raise AssertionError('fork child closed inherited pool')
            print('child rejected', flush=True)
        else:
            raise AssertionError('fork child admitted async work')
    asyncio.run(try_reuse())
    if unstarted:
        async def await_inherited():
            try:
                await operation
            except RuntimeError as error:
                assert 'cannot be reused after fork' in str(error)
            else:
                raise AssertionError('fork child awaited inherited work')
        asyncio.run(await_inherited())
    else:
        operation.cancel()
        host_task.cancel()
        loop.run_until_complete(asyncio.gather(operation, host_task, return_exceptions=True))
        loop.close()
    # Use normal exit so inherited atexit hooks actually run.
    sys.exit(0)

deadline = time.monotonic() + 5
while time.monotonic() < deadline:
    waited, status = os.waitpid(pid, os.WNOHANG)
    if waited:
        assert os.waitstatus_to_exitcode(status) == 0, status
        break
    time.sleep(0.01)
else:
    os.kill(pid, signal.SIGKILL)
    os.waitpid(pid, 0)
    raise AssertionError('fork child hung while exiting')
if unstarted:
    operation.close()
else:
    operation.cancel()
    host_task.cancel()
    loop.run_until_complete(asyncio.gather(operation, host_task, return_exceptions=True))
    loop.close()
print('parent finished', flush=True)
""",
            str(unstarted),
        ],
        capture_output=True,
        text=True,
        timeout=30,
    )
    assert result.returncode == snapshot(0), result.stderr
    assert result.stdout == snapshot('child rejected\nparent finished\n'), result.stderr
    assert 'PanicException' not in result.stderr
    assert 'Exception in callback' not in result.stderr


async def test_sync_callback_can_return_nested_async_coroutine():
    async with AsyncMonty(max_processes=2) as pool:
        async with pool.checkout() as outer, pool.checkout() as inner:

            async def await_coroutine(coroutine: Awaitable[object]) -> object:
                assert asyncio.iscoroutine(coroutine)
                return await coroutine

            def nested() -> Awaitable[object]:
                return await_coroutine(inner.feed_run('42'))

            result = await outer.feed_run('await nested()', external_lookup={'nested': nested})
            assert result == 42
