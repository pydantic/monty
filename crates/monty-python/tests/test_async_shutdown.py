from __future__ import annotations

import asyncio
import subprocess
import sys

import pytest
from inline_snapshot import snapshot

from pydantic_monty import AsyncMonty


def test_asyncio_wake_finishes_before_interpreter_shutdown():
    result = subprocess.run(
        [
            sys.executable,
            '-X',
            'faulthandler',
            '-c',
            """
import atexit
import asyncio
import contextlib
import threading
import time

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
    assert closing.wait(10)
    deadline = time.monotonic() + 5
    try:
        # The wake stays blocked until the shutdown hook closes admission.
        while time.monotonic() < deadline:
            try:
                AsyncMonty().__aenter__().close()
            except RuntimeError as error:
                assert 'Monty async runtime is shutting down' in str(error)
                return
            time.sleep(.001)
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


def test_async_call_from_later_shutdown_callback_fails_without_hanging():
    result = subprocess.run(
        [
            sys.executable,
            '-X',
            'faulthandler',
            '-c',
            """
import atexit
import asyncio

async def run():
    async with AsyncMonty() as pool:
        async with pool.checkout() as session:
            assert await session.feed_run('1 + 1') == 2

def late_callback():
    try:
        asyncio.run(run())
    except RuntimeError as error:
        assert 'Monty async runtime is shutting down' in str(error)
        print('rejected', flush=True)

# Runs after the extension's drain hook because atexit uses reverse order.
atexit.register(late_callback)
from pydantic_monty import AsyncMonty
asyncio.run(run())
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

            async def await_coroutine(coroutine):
                assert asyncio.iscoroutine(coroutine)
                return await coroutine

            def nested():
                return await_coroutine(inner.feed_run('42'))

            result = await outer.feed_run('await nested()', external_lookup={'nested': nested})
            assert result == 42
