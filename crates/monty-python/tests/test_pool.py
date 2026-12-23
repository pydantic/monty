"""Pool lifecycle tests: checkout/reuse, crash recovery, timeouts, concurrency."""

from __future__ import annotations

import asyncio
import os
import signal
import subprocess
import sys
import threading
from typing import Any, cast

import pytest
from conftest import RunMonty
from inline_snapshot import snapshot

from pydantic_monty import (
    AsyncMonty,
    Monty,
    MontyConfigurationError,
    MontyCrashedError,
    MontyRuntimeError,
    MontySession,
)


def test_basic_execution(monty_run: RunMonty):
    assert monty_run('1 + 2') == snapshot(3)


def test_pool_construction_imports_no_modules_lazily():
    # hosts that run `pydantic_monty` under an import-restricted environment
    # (e.g. Temporal's workflow sandbox) fail any module first imported after
    # the initial load — pool construction must not trigger a `pydantic_monty.*`
    # import, which is why `_monty`'s init imports `_binary` and caches the
    # resolver. A fresh interpreter is required since pytest has already
    # imported the module.
    code = """\
import sys

import pydantic_monty

loaded = set(sys.modules)
with pydantic_monty.Monty() as pool, pool.checkout() as session:
    session.feed_run('1 + 1')
late = sorted(name for name in sys.modules.keys() - loaded if name.startswith('pydantic_monty'))
print(late)
"""
    result = subprocess.run([sys.executable, '-c', code], check=True, capture_output=True, text=True)
    assert result.stdout == snapshot('[]\n')


def test_session_state_persists_across_feeds(pool: Monty):
    with pool.checkout() as session:
        session.feed_run('x = 40')
        assert session.feed_run('x + 2') == snapshot(42)


def test_nested_entry_keeps_the_active_checkout(pool: Monty):
    with pool.checkout() as session:
        session.feed_run('x = 40')
        with pytest.raises(RuntimeError) as exc_info:
            session.__enter__()
        assert str(exc_info.value) == snapshot('session is already entered')
        assert session.feed_run('x + 2') == snapshot(42)


def test_sessions_are_isolated(pool: Monty):
    with pool.checkout() as session:
        session.feed_run('leaky = 1')
    # a new session reuses the worker process but never its state
    with pool.checkout() as session:
        with pytest.raises(MontyRuntimeError) as exc_info:
            session.feed_run('leaky')
        assert exc_info.value.display(format='msg') == snapshot("name 'leaky' is not defined")


def test_runtime_error_preserves_session(pool: Monty):
    with pool.checkout() as session:
        session.feed_run('kept = 41')
        with pytest.raises(MontyRuntimeError) as exc_info:
            session.feed_run('1 / 0')
        assert exc_info.value.display(format='msg') == snapshot('division by zero')
        # the session (and its globals) survives the error
        assert session.feed_run('kept + 1') == snapshot(42)


def test_pool_not_entered():
    pool = Monty()
    session = pool.checkout()
    with pytest.raises(RuntimeError) as exc_info:
        session.__enter__()
    assert exc_info.value.args[0] == snapshot(
        'the pool is not active — enter the Monty / AsyncMonty context manager first'
    )


def test_dump_returns_bytes(session: MontySession) -> None:
    session.feed_run('x = 1')
    state = session.dump()
    assert isinstance(state, bytes)
    assert len(state) > 0


def test_worker_crash_raises_crashed_error_and_pool_recovers(pool: Monty):
    with pool.checkout() as session:
        pid = session.worker_pid
        assert pid is not None

        def kill_soon() -> None:
            os.kill(pid, signal.SIGKILL if sys.platform != 'win32' else signal.SIGTERM)

        killer = threading.Timer(0.2, kill_soon)
        killer.start()
        with pytest.raises(MontyCrashedError) as exc_info:
            session.feed_run('while True:\n    pass')
        killer.join()
        assert exc_info.value.timed_out is False

    # the pool replaces the dead worker transparently
    with pool.checkout() as session:
        assert session.feed_run('1 + 1') == snapshot(2)


def test_worker_pid_mid_turn_does_not_deadlock(pool: Monty):
    # regression: `worker_pid` used to block on the checkout lock while
    # holding the GIL; with the turn thread blocked in a print callback
    # needing the GIL, both threads deadlocked. The getter is now
    # non-blocking and returns None while a turn is in flight.
    with pool.checkout() as session:
        in_print = threading.Event()
        pid_checked = threading.Event()
        mid_turn_pid: list[int | None] = []

        def on_print(stream: str, text: str) -> None:
            in_print.set()
            # hold the turn (and the checkout lock) until the getter has run
            pid_checked.wait(timeout=10)

        def poll_pid() -> None:
            in_print.wait(timeout=10)
            mid_turn_pid.append(session.worker_pid)
            pid_checked.set()

        poller = threading.Thread(target=poll_pid)
        poller.start()
        session.feed_run("print('x')", print_callback=on_print)
        poller.join(timeout=10)
        assert not poller.is_alive()
        assert mid_turn_pid == [None]
        # idle again: the getter sees the worker
        assert session.worker_pid is not None


def test_one_checkout_per_worker_gets_a_fresh_process_each_time():
    # every session gets a fresh process; the background refill itself is covered by monty-pool's tests
    pids: set[int | None] = set()
    with Monty(min_processes=2, max_processes=2, max_checkouts_per_worker=1) as pool:
        for i in range(4):
            with pool.checkout() as session:
                pids.add(session.worker_pid)
                assert session.feed_run(f'{i} * 2') == i * 2
    assert None not in pids
    assert len(pids) == snapshot(4)


def test_pre_warm_pool_serves_concurrent_sessions():
    # what `pre_warm` keeps ready is covered by monty-pool's tests: nothing here can see idle workers
    with Monty(pre_warm=2, max_processes=3) as pool:
        with pool.checkout() as first, pool.checkout() as second:
            assert first.feed_run('1 + 1') == snapshot(2)
            assert second.feed_run('2 + 2') == snapshot(4)
            assert first.worker_pid != second.worker_pid


async def test_async_pre_warm_pool_serves_concurrent_sessions():
    async with AsyncMonty(pre_warm=2, max_processes=3) as pool:
        async with pool.checkout() as first, pool.checkout() as second:
            assert await first.feed_run('1 + 1') == snapshot(2)
            assert await second.feed_run('2 + 2') == snapshot(4)
            assert first.worker_pid != second.worker_pid


def test_pre_warm_above_max_processes_is_refused():
    with pytest.raises(MontyConfigurationError) as exc_info:
        with Monty(pre_warm=3, max_processes=2):
            pass
    assert str(exc_info.value) == snapshot('invalid pool size: pre_warm=3 max_processes=2')


@pytest.mark.parametrize(
    'kwargs,recycled',
    [
        pytest.param({}, True, id='default'),
        pytest.param({'max_checkouts_per_worker': None}, False, id='none'),
    ],
)
def test_default_recycles_after_1000_checkouts(kwargs: dict[str, Any], recycled: bool):
    with Monty(max_processes=1, **kwargs) as pool:
        pids: list[int | None] = []
        for _ in range(1001):
            with pool.checkout() as session:
                pids.append(session.worker_pid)
    assert len(set(pids[:1000])) == 1
    assert (pids[1000] != pids[0]) == recycled


def test_request_timeout_kills_hung_worker():
    with Monty(request_timeout=0.3) as pool:
        with pool.checkout() as session:
            with pytest.raises(MontyCrashedError) as exc_info:
                session.feed_run('while True:\n    pass')
            assert exc_info.value.timed_out is True
        with pool.checkout() as session:
            assert session.feed_run('2 + 2') == snapshot(4)


def test_max_memory_leaves_normal_work_alone():
    # a session's limit must not disturb work that stays inside it
    with Monty() as pool:
        with pool.checkout(limits={'max_memory': 1024**2}) as session:
            assert session.feed_run('1 + 1') == snapshot(2)


def test_refused_allocation_raises_memory_error():
    # no `max_memory`, so the sandbox tracker allows this outright: the
    # allocation is refused below the interpreter, which kills the worker but
    # still reports MemoryError rather than an unclassifiable crash
    with Monty() as pool:
        with pool.checkout() as session:
            with pytest.raises(MontyRuntimeError) as exc_info:
                session.feed_run("x = ' ' * (1 << 60)")
            assert str(exc_info.value) == snapshot(
                'MemoryError: the worker exceeded its memory limit and was terminated'
            )
            assert isinstance(exc_info.value.exception(), MemoryError)
        # unlike an in-sandbox exception this took the worker with it, but the
        # pool replaces it for the next checkout
        with pool.checkout() as session:
            assert session.feed_run('1 + 1') == snapshot(2)


def test_exceeding_max_memory_in_the_allocator_raises_memory_error():
    # the fed snippet is memory the interpreter never accounts for — the worker
    # buys a frame buffer for it before it sees the code — so a snippet far
    # larger than the limit is caught by the allocator
    with Monty() as pool:
        with pool.checkout(limits={'max_memory': 1024}) as session:
            with pytest.raises(MontyRuntimeError) as exc_info:
                session.feed_run('# ' + 'a' * (16 * 1024 * 1024))
            assert str(exc_info.value) == snapshot(
                'MemoryError: the worker exceeded its memory limit and was terminated'
            )
            assert isinstance(exc_info.value.exception(), MemoryError)
        # this outcome takes the worker with it; the pool replaces it
        with pool.checkout() as session:
            assert session.feed_run('1 + 1') == snapshot(2)


def test_concurrent_sessions_run_in_parallel(pool: Monty):
    results: list[object] = []

    def worker(value: int) -> None:
        with pool.checkout() as session:
            results.append(session.feed_run('v * 2', inputs={'v': value}))

    threads = [threading.Thread(target=worker, args=(i,)) for i in (1, 2, 3)]
    for t in threads:
        t.start()
    for t in threads:
        t.join()
    assert sorted(results) == snapshot([2, 4, 6])  # pyright: ignore[reportArgumentType]


def test_limits_enforced_in_worker(pool: Monty):
    with pool.checkout(limits={'max_feed_duration_secs': 0.1}) as session:
        with pytest.raises(MontyRuntimeError) as exc_info:
            session.feed_run('while True:\n    pass')
        assert exc_info.value.display(format='type-msg').startswith('TimeoutError')


def test_deep_external_function_argument_crosses(pool: Monty):
    # arguments cross as a flat node arena, so a deeply nested value reaches
    # the host intact
    code = """
x = [1]
for _ in range(300):
    x = [x]
f(x)
"""

    def f(v: object) -> int:
        depth = 0
        while isinstance(v, list):
            (v,) = cast('list[object]', v)
            depth += 1
        return depth

    with pool.checkout() as session:
        result = session.feed_run(code, external_lookup={'f': f})
    assert result == snapshot(301)


# === async variants ===


async def test_async_basic_execution():
    async with AsyncMonty() as pool:
        async with pool.checkout() as session:
            assert await session.feed_run('21 * 2') == snapshot(42)


async def test_async_crash_recovery():
    async with AsyncMonty() as pool:
        async with pool.checkout() as session:
            pid = session.worker_pid
            assert pid is not None

            async def kill_soon() -> None:
                await asyncio.sleep(0.2)
                os.kill(pid, signal.SIGKILL if sys.platform != 'win32' else signal.SIGTERM)

            kill_task = asyncio.create_task(kill_soon())
            with pytest.raises(MontyCrashedError):
                await session.feed_run('while True:\n    pass')
            await kill_task

        async with pool.checkout() as session:
            assert await session.feed_run('1 + 1') == snapshot(2)


async def test_async_concurrent_sessions():
    async with AsyncMonty(min_processes=2) as pool:

        async def run(value: int) -> object:
            async with pool.checkout() as session:
                return await session.feed_run('v * 2', inputs={'v': value})

        results = await asyncio.gather(run(1), run(2), run(3))
    assert results == snapshot([2, 4, 6])


async def test_async_dump():
    async with AsyncMonty() as pool:
        async with pool.checkout() as session:
            await session.feed_run('x = 1')
            state = await session.dump()
            assert isinstance(state, bytes)
            assert len(state) > 0


async def test_async_pool_not_entered():
    pool = AsyncMonty()
    session = pool.checkout()
    with pytest.raises(RuntimeError) as exc_info:
        await session.__aenter__()
    assert exc_info.value.args[0] == snapshot(
        'the pool is not active — enter the Monty / AsyncMonty context manager first'
    )
