"""Tests for the suspendable `feed_start` surface and `load_snapshot`."""

from __future__ import annotations

import asyncio
import uuid
from concurrent.futures import ThreadPoolExecutor
from dataclasses import dataclass
from pathlib import Path
from typing import Any

import pytest
from inline_snapshot import snapshot

from pydantic_monty import (
    AsyncFunctionSnapshot,
    AsyncFutureSnapshot,
    AsyncMonty,
    AsyncNameLookupSnapshot,
    ClassInstance,
    ClassType,
    FunctionSnapshot,
    FutureSnapshot,
    Monty,
    MontyComplete,
    MontyRuntimeError,
    MontySession,
    MountDir,
    NameLookupSnapshot,
    OsFunction,
    SourceRange,
)


@dataclass
class _Counter:
    value: int

    def add(self, n: int) -> int:
        return self.value + n

    @staticmethod
    def read() -> int:
        return 42


def test_function_call_suspends_then_completes(session: MontySession):
    snap = session.feed_start('x = add(2, 3)\nx * 10')
    assert isinstance(snap, FunctionSnapshot)
    assert snap.function_name == snapshot('add')
    assert snap.args == snapshot((2, 3))
    assert snap.kwargs == snapshot({})
    assert snap.is_os_function == snapshot(False)
    assert snap.object_id == snapshot(None)
    done = snap.resume({'return_value': 5})
    assert isinstance(done, MontyComplete)
    assert done.output == snapshot(50)


def test_kwargs_surface(session: MontySession):
    snap = session.feed_start('greet(name="ada", times=2)')
    assert isinstance(snap, FunctionSnapshot)
    assert snap.kwargs == snapshot({'name': 'ada', 'times': 2})


def test_method_call_snapshot_has_object_id(session: MontySession):
    # a sandbox method call on a host instance surfaces as a FunctionSnapshot
    # whose object_id is the receiver's session uuid (not included in args)
    counter = _Counter(value=5)
    snap = session.feed_start('c.add(3)', inputs={'c': ClassInstance(counter, allowed_methods='all')})
    assert isinstance(snap, FunctionSnapshot)
    assert snap.function_name == snapshot('add')
    assert isinstance(snap.object_id, uuid.UUID)
    assert snap.args == snapshot((3,))
    done = snap.resume_auto()
    assert isinstance(done, MontyComplete)
    assert done.output == snapshot(8)


def test_lazy_attr_name_lookup_snapshot_has_object_id(session: MontySession):
    # a lazy attribute read surfaces as a NameLookupSnapshot scoped to the instance
    counter = _Counter(value=7)
    snap = session.feed_start('c.value', inputs={'c': ClassInstance(counter, lazy_attrs='all')})
    assert isinstance(snap, NameLookupSnapshot)
    assert snap.variable_name == snapshot('value')
    assert isinstance(snap.object_id, uuid.UUID)
    done = snap.resume_auto()
    assert isinstance(done, MontyComplete)
    assert done.output == snapshot(7)


def test_resume_with_exception_instance(session: MontySession):
    snap = session.feed_start('r = None\ntry:\n    boom()\nexcept ValueError as e:\n    r = str(e)\nr')
    assert isinstance(snap, FunctionSnapshot)
    done = snap.resume({'exception': ValueError('nope')})
    assert isinstance(done, MontyComplete)
    assert done.output == snapshot('nope')


def test_resume_with_exc_type(session: MontySession):
    snap = session.feed_start('r = None\ntry:\n    boom()\nexcept ValueError as e:\n    r = str(e)\nr')
    assert isinstance(snap, FunctionSnapshot)
    done = snap.resume({'exc_type': 'ValueError', 'message': 'bad'})
    assert isinstance(done, MontyComplete)
    assert done.output == snapshot('bad')


def test_name_lookup_resume_with_value(session: MontySession):
    snap = session.feed_start('missing + 1')
    assert isinstance(snap, NameLookupSnapshot)
    assert snap.variable_name == snapshot('missing')
    done = snap.resume(value=41)
    assert isinstance(done, MontyComplete)
    assert done.output == snapshot(42)


def test_name_lookup_resume_with_none_value(session: MontySession):
    # an explicit None binds the name to None — distinct from omitting value,
    # which raises NameError
    snap = session.feed_start('x = missing\nx is None')
    assert isinstance(snap, NameLookupSnapshot)
    done = snap.resume(value=None)
    assert isinstance(done, MontyComplete)
    assert done.output == snapshot(True)


def test_name_lookup_resume_without_value_raises_name_error(session: MontySession):
    snap = session.feed_start('missing + 1')
    assert isinstance(snap, NameLookupSnapshot)
    with pytest.raises(MontyRuntimeError) as exc_info:
        snap.resume()
    assert exc_info.value.display(format='msg') == snapshot("name 'missing' is not defined")


@pytest.mark.parametrize('expression', ['lookup()', 'missing', "Path('/data').read_text()", 'await lookup()'])
def test_abort_keeps_session_without_running_handlers(session: MontySession, expression: str):
    snap = session.feed_start(f"""
from pathlib import Path
events = ['before']
try:
    {expression}
except:
    events.append('caught')
finally:
    events.append('cleanup')
events.append('after')
""")
    if expression.startswith('await'):
        assert isinstance(snap, FunctionSnapshot)
        snap = snap.resume({'future': ...})
        assert isinstance(snap, FutureSnapshot)
    assert not isinstance(snap, MontyComplete)
    assert snap.abort() is None
    assert session.feed_run('events') == snapshot(['before'])
    with pytest.raises(RuntimeError) as exc_info:
        snap.dump()
    assert str(exc_info.value) == snapshot('cannot dump a snapshot that has already been aborted')


def test_abort_and_resume_are_mutually_exclusive(session: MontySession):
    first = session.feed_start('first()')
    assert isinstance(first, FunctionSnapshot)
    first.abort()
    second = session.feed_start('second()')
    assert isinstance(second, FunctionSnapshot)
    with pytest.raises(RuntimeError) as exc_info:
        first.resume({'return_value': 1})
    assert str(exc_info.value) == snapshot('snapshot has already been aborted')
    with pytest.raises(RuntimeError) as exc_info:
        first.abort()
    assert str(exc_info.value) == snapshot('snapshot has already been aborted')
    assert isinstance(second.resume({'return_value': 2}), MontyComplete)
    with pytest.raises(RuntimeError) as exc_info:
        second.abort()
    assert str(exc_info.value) == snapshot('snapshot has already been resumed')


@pytest.mark.parametrize('during_conversion', [False, True])
def test_resume_losing_to_abort_cannot_grant_methods(session: MontySession, during_conversion: bool):
    snap = session.feed_start('f()', inputs={'Counter': ClassType(_Counter)})
    assert isinstance(snap, FunctionSnapshot)
    abort = snap.abort

    class Answer(tuple[int]):
        @property
        def _fields(self) -> tuple[str]:
            abort()
            return ('value',)

    if not during_conversion:
        abort()
    with pytest.raises(RuntimeError) as exc_info:
        snap.resume({'return_value': [ClassType(_Counter, allowed_methods={'read'}), Answer((1,))]})
    assert str(exc_info.value) == snapshot('snapshot has already been aborted')
    with pytest.raises(MontyRuntimeError) as denied:
        session.feed_run('Counter.read()')
    assert str(denied.value) == snapshot("AttributeError: type object '_Counter' has no attribute 'read'")


def test_reentry_starts_with_fresh_host_permissions(pool: Monty):
    session = pool.checkout()
    with session:
        allowed = ClassType(_Counter, allowed_methods={'read'})
        assert session.feed_run('Counter.read()', inputs={'Counter': allowed}) == snapshot(42)
    with session:
        with pytest.raises(MontyRuntimeError) as exc_info:
            session.feed_run('type(c).read()', inputs={'c': ClassInstance(_Counter(1))})
        assert str(exc_info.value) == snapshot("AttributeError: type object '_Counter' has no attribute 'read'")


@pytest.mark.parametrize('abort', [True, False])
def test_snapshot_cannot_drive_a_new_checkout(pool: Monty, abort: bool):
    calls: list[int] = []
    session = pool.checkout()
    with session:
        stale = session.feed_start('old(1)', external_lookup={'old': calls.append})
        assert isinstance(stale, FunctionSnapshot)
    with session:
        current = session.feed_start('current()')
        assert isinstance(current, FunctionSnapshot)
        with pytest.raises(RuntimeError) as exc_info:
            if abort:
                stale.abort()
            else:
                stale.resume_auto()
        assert str(exc_info.value) == snapshot('this checkout has already been finished')
        assert calls == snapshot([])
        done = current.resume({'return_value': 42})
        assert isinstance(done, MontyComplete)
        assert done.output == snapshot(42)


def test_double_resume_raises(session: MontySession):
    snap = session.feed_start('f()')
    assert isinstance(snap, FunctionSnapshot)
    snap.resume({'return_value': 1})
    with pytest.raises(RuntimeError) as exc_info:
        snap.resume({'return_value': 2})
    assert str(exc_info.value) == snapshot('snapshot has already been resumed')


def test_dump_after_resume_raises(session: MontySession):
    # a resumed snapshot is a spent cursor — dumping it would serialize the
    # advanced session state, not this suspension, so it is rejected
    snap = session.feed_start('f()')
    assert isinstance(snap, FunctionSnapshot)
    snap.dump()  # dumping a live (un-resumed) snapshot is fine
    snap.resume({'return_value': 1})
    with pytest.raises(RuntimeError) as exc_info:
        snap.dump()
    assert str(exc_info.value) == snapshot('cannot dump a snapshot that has already been resumed')


def test_feed_while_suspended_raises(session: MontySession):
    session.feed_start('f()')
    with pytest.raises(RuntimeError) as exc_info:
        session.feed_run('1 + 1')
    assert exc_info.value.args[0] == snapshot(
        'monty worker protocol error: feed called while a suspension is awaiting an answer'
    )


def test_resume_has_no_mount_arg(session: MontySession):
    # mounts are fixed for the feed: resume takes no mount=, so passing one is
    # a plain unexpected-keyword TypeError (go through Any to bypass the stub).
    snap = session.feed_start('f()')
    assert isinstance(snap, FunctionSnapshot)
    untyped_snap: Any = snap
    with pytest.raises(TypeError) as exc_info:
        untyped_snap.resume({'return_value': 1}, mount=[])
    assert exc_info.value.args[0] == snapshot("FunctionSnapshot.resume() got an unexpected keyword argument 'mount'")
    # the rejected call did not consume the snapshot — it can still be answered
    done = snap.resume({'return_value': 1})
    assert isinstance(done, MontyComplete)


def test_os_call_surfaces_without_handler(session: MontySession):
    snap = session.feed_start("from pathlib import Path\nPath('/etc/x').read_text()")
    assert isinstance(snap, FunctionSnapshot)
    assert snap.is_os_function == snapshot(True)
    assert snap.function_name == snapshot('Path.read_text')


def test_os_handler_used_by_resume_auto(session: MontySession):
    """`feed_start` surfaces the OS call even with `os=`; `resume_auto` answers it."""

    def handle_os(*, name: OsFunction, args: tuple[Any, ...], **_: Any) -> str:
        assert name == 'Path.read_text'
        return 'file body'

    snap = session.feed_start(
        "from pathlib import Path\nPath('/data/x').read_text()",
        os=handle_os,
    )
    assert isinstance(snap, FunctionSnapshot)
    assert snap.is_os_function == snapshot(True)
    done = snap.resume_auto()
    assert isinstance(done, MontyComplete)
    assert done.output == snapshot('file body')


def test_future_mechanism_sync(session: MontySession):
    code = 'import asyncio\nasync def main():\n    return await go()\nasyncio.run(main())'
    snap = session.feed_start(code)
    assert isinstance(snap, FunctionSnapshot)
    assert snap.function_name == snapshot('go')
    call_id = snap.call_id
    nxt = snap.resume({'future': ...})
    assert isinstance(nxt, FutureSnapshot)
    assert nxt.pending_call_ids == [call_id]
    done = nxt.resume({call_id: {'return_value': 99}})
    assert isinstance(done, MontyComplete)
    assert done.output == snapshot(99)


def test_function_call_position(session: MontySession):
    code = 'x = 1\ny = add(x, 2) + 1'
    snap = session.feed_start(code)
    assert isinstance(snap, FunctionSnapshot)
    assert snap.position.dict() == snapshot({'filename': '<python-input-0>', 'start': 10, 'end': 19})
    assert repr(snap.position) == snapshot("SourceRange(filename='<python-input-0>', start=10, end=19)")
    assert snap.position == SourceRange(filename='<python-input-0>', start=10, end=19)
    # offsets are UTF-8 bytes: slice the encoded source
    assert code.encode()[snap.position.start : snap.position.end].decode() == snapshot('add(x, 2)')


def test_position_counts_utf8_bytes(session: MontySession):
    # the two-byte `é` puts the call at byte 13 but character 12
    code = "x = 'é'\ny = add(x, 2)"
    snap = session.feed_start(code)
    assert isinstance(snap, FunctionSnapshot)
    assert snap.position == SourceRange(filename='<python-input-0>', start=13, end=22)
    assert code.encode()[snap.position.start : snap.position.end].decode() == snapshot('add(x, 2)')


def test_position_inside_a_function_from_an_earlier_feed(session: MontySession):
    session.feed_run('def helper(n):\n    return fetch(n)')
    snap = session.feed_start('helper(3)')
    assert isinstance(snap, FunctionSnapshot)
    assert snap.position.dict() == snapshot({'filename': '<python-input-0>', 'start': 26, 'end': 34})


def test_position_inside_eval_indexes_the_unstripped_string(session: MontySession):
    snap = session.feed_start("eval('  1 + fetch()')")
    assert isinstance(snap, FunctionSnapshot)
    assert snap.position.dict() == snapshot({'filename': '<string>', 'start': 6, 'end': 13})


def test_name_lookup_position(session: MontySession):
    snap = session.feed_start('total = 1 + missing')
    assert isinstance(snap, NameLookupSnapshot)
    assert snap.position.dict() == snapshot({'filename': '<python-input-0>', 'start': 12, 'end': 19})


def test_os_call_position(session: MontySession):
    snap = session.feed_start("from pathlib import Path\nPath('/etc/x').read_text()")
    assert isinstance(snap, FunctionSnapshot)
    assert snap.is_os_function == snapshot(True)
    assert snap.position.dict() == snapshot({'filename': '<python-input-0>', 'start': 25, 'end': 51})


def test_future_snapshot_position_is_the_top_level_await(session: MontySession):
    snap = session.feed_start(
        'import asyncio\n\nasync def go():\n    return await fetch()\n\nawait asyncio.gather(go(), go())'
    )
    assert isinstance(snap, FunctionSnapshot)
    assert snap.position.dict() == snapshot({'filename': '<python-input-0>', 'start': 49, 'end': 56})
    second = snap.resume({'future': ...})
    assert isinstance(second, FunctionSnapshot)
    futures = second.resume({'future': ...})
    assert isinstance(futures, FutureSnapshot)
    assert futures.position.dict() == snapshot({'filename': '<python-input-0>', 'start': 58, 'end': 90})


def test_position_survives_dump_and_load(pool: Monty):
    with pool.checkout() as session:
        snap = session.feed_start('y = fetch()\ny + 1')
        assert isinstance(snap, FunctionSnapshot)
        blob = snap.dump()

    with pool.checkout() as session:
        loaded_snap = session.load_snapshot(blob)
        assert isinstance(loaded_snap, FunctionSnapshot)
        assert loaded_snap.position.dict() == snapshot({'filename': '<python-input-0>', 'start': 4, 'end': 11})


def test_failed_future_batch_discards_host_permissions(session: MontySession):
    snap = session.feed_start('a = f()\nb = f()\nawait a', inputs={'Counter': ClassType(_Counter)})
    assert isinstance(snap, FunctionSnapshot)
    second = snap.resume({'future': ...})
    assert isinstance(second, FunctionSnapshot)
    pending = second.resume({'future': ...})
    assert isinstance(pending, FutureSnapshot)
    allowed = ClassType(_Counter, allowed_methods={'read'})
    invalid: Any = {snap.call_id: {'return_value': allowed}, second.call_id: {'future': ...}}
    with pytest.raises(TypeError) as exc_info:
        pending.resume(invalid)
    assert (
        str(exc_info.value)
        == f'future {second.call_id} cannot resolve to another future; provide a return value or exception'
    )
    pending.abort()
    with pytest.raises(MontyRuntimeError) as denied:
        session.feed_run('Counter.read()')
    assert str(denied.value) == snapshot("AttributeError: type object '_Counter' has no attribute 'read'")

    retry = session.feed_start('x = f()')
    assert isinstance(retry, FunctionSnapshot)
    assert isinstance(retry.resume({'return_value': allowed}), MontyComplete)
    assert session.feed_run('x.read()') == snapshot(42)


def test_future_cannot_resolve_to_future(session: MontySession):
    # a future must settle to a value/exception; resolving with another future
    # is rejected up front, without consuming the (single-use) snapshot
    code = 'import asyncio\nasync def main():\n    return await go()\nasyncio.run(main())'
    snap = session.feed_start(code)
    assert isinstance(snap, FunctionSnapshot)
    call_id = snap.call_id
    nxt = snap.resume({'future': ...})
    assert isinstance(nxt, FutureSnapshot)
    # a future result is not a settled result, so the stub rejects it too —
    # go through Any to exercise the runtime guard
    untyped_nxt: Any = nxt
    with pytest.raises(TypeError) as exc_info:
        untyped_nxt.resume({call_id: {'future': ...}})
    # message embeds the runtime call id, so compare directly rather than snapshot
    assert (
        exc_info.value.args[0]
        == f'future {call_id} cannot resolve to another future; provide a return value or exception'
    )
    # the rejected resolution did not consume the snapshot — it still resolves
    done = nxt.resume({call_id: {'return_value': 7}})
    assert isinstance(done, MontyComplete)
    assert done.output == snapshot(7)


def test_dump_at_suspension_then_load_and_resume(pool: Monty):
    with pool.checkout() as session:
        snap = session.feed_start('y = fetch()\ny + 1')
        assert isinstance(snap, FunctionSnapshot)
        blob = snap.dump()

    with pool.checkout() as session:
        loaded_snap = session.load_snapshot(blob)
        assert isinstance(loaded_snap, FunctionSnapshot)
        assert loaded_snap.function_name == snapshot('fetch')
        done = loaded_snap.resume({'return_value': 41})
        assert isinstance(done, MontyComplete)
        assert done.output == snapshot(42)


def test_dump_keeps_the_feeds_working_directory(pool: Monty):
    # cwd is session state and travels inside a mid-feed dump, so the
    # restoring session needs no `cwd=`
    with pool.checkout() as session:
        snap = session.feed_start('import os\nfetch()\nos.getcwd()', cwd='/work')
        assert isinstance(snap, FunctionSnapshot)
        blob = snap.dump()

    with pool.checkout() as session:
        loaded_snap = session.load_snapshot(blob)
        assert isinstance(loaded_snap, FunctionSnapshot)
        done = loaded_snap.resume({'return_value': None})
        assert isinstance(done, MontyComplete)
        assert done.output == snapshot('/work')


@pytest.mark.parametrize(
    'expression, expected',
    [
        ("open('./hello.txt').name", './hello.txt'),
        ("open(b'./hello.txt').name", b'./hello.txt'),
        ("[str(p) for p in Path('.').iterdir()]", ['hello.txt']),
    ],
)
def test_dump_keeps_original_filesystem_paths(pool: Monty, tmp_path: Path, expression: str, expected: Any):
    """Original path spelling survives suspension before the host returns a result."""
    (tmp_path / 'hello.txt').write_text('hi')
    with pool.checkout() as session:
        snap = session.feed_start('from pathlib import Path\n' + expression, cwd='/data')
        assert isinstance(snap, FunctionSnapshot)
        blob = snap.dump()

    with MountDir(host_path=tmp_path, virtual_path='/data') as mount:
        with pool.checkout() as session:
            loaded = session.load_snapshot(blob, mount=mount)
            assert isinstance(loaded, FunctionSnapshot)
            done = loaded.resume_auto()
            assert isinstance(done, MontyComplete)
            assert done.output == expected


def test_dump_keeps_open_file_name_and_target(pool: Monty, tmp_path: Path):
    """The display name and I/O target both survive dumping an already-open file."""
    (tmp_path / 'hello.txt').write_text('hi')
    with MountDir(host_path=tmp_path, virtual_path='/data') as mount:
        with pool.checkout() as session:
            session.feed_run("f = open('./hello.txt')", mount=mount)
            blob = session.dump()
        with pool.checkout() as session:
            session.load_session(blob)
            assert session.feed_run('(f.name, f.read())', cwd='/', mount=mount) == ('./hello.txt', 'hi')


def test_loaded_snapshot_reports_the_dumps_script_name(pool: Monty):
    # script_name travels inside the dump; the restored snapshot reports the
    # dump's name, not the (differently-configured) restoring session's
    with pool.checkout(script_name='original.py') as session:
        snap = session.feed_start('fetch()')
        assert isinstance(snap, FunctionSnapshot)
        assert snap.script_name == snapshot('original.py')
        blob = snap.dump()

    with pool.checkout(script_name='different.py') as session:
        loaded_snap = session.load_snapshot(blob)
        assert isinstance(loaded_snap, FunctionSnapshot)
        assert loaded_snap.script_name == snapshot('original.py')


def test_mounts_restored_on_load_when_resupplied(pool: Monty, tmp_path: Path):
    # Re-supplying the feed's mounts to load_snapshot rebuilds the mount table,
    # so `resume_auto` on the restored feed's mounted read is served from it.
    (tmp_path / 'hello.txt').write_text('hi')
    mount = MountDir(host_path=str(tmp_path), virtual_path='/data', mode='read-only')
    code = "f()\nfrom pathlib import Path\nPath('/data/hello.txt').read_text()"
    with pool.checkout() as session:
        snap = session.feed_start(code, mount=mount)
        assert isinstance(snap, FunctionSnapshot)
        assert snap.function_name == snapshot('f')
        blob = snap.dump()

    with pool.checkout() as session:
        loaded_snap = session.load_snapshot(blob, mount=mount)
        assert isinstance(loaded_snap, FunctionSnapshot)
        read = loaded_snap.resume({'return_value': None})
        assert isinstance(read, FunctionSnapshot)
        assert read.is_os_function
        assert read.function_name == snapshot('Path.read_text')
        done = read.resume_auto()
        assert isinstance(done, MontyComplete)
        assert done.output == snapshot('hi')


def test_load_snapshot_mid_os_call_serviced_by_mount(pool: Monty, tmp_path: Path):
    # A dump taken while suspended on an OS call retains the call payload, so a
    # mount supplied to load_snapshot can answer the re-announced call even
    # though the original feed had none.
    (tmp_path / 'hello.txt').write_text('hi')
    code = "from pathlib import Path\nPath('/data/hello.txt').read_text()"
    with pool.checkout() as session:
        # no mount: the read surfaces as an OS-call snapshot
        snap = session.feed_start(code)
        assert isinstance(snap, FunctionSnapshot)
        assert snap.is_os_function
        assert snap.function_name == snapshot('Path.read_text')
        blob = snap.dump()

    mount = MountDir(host_path=(tmp_path), virtual_path='/data', mode='read-only')
    with pool.checkout() as session:
        loaded_snap = session.load_snapshot(blob, mount=mount)
        assert isinstance(loaded_snap, FunctionSnapshot)
        assert loaded_snap.is_os_function
        done = loaded_snap.resume_auto()
        assert isinstance(done, MontyComplete)
        assert done.output == snapshot('hi')


def test_load_snapshot_mid_os_call_retains_payload(pool: Monty, tmp_path: Path):
    # Without a mount the re-announced OS call surfaces to the caller — with
    # its full payload (name, args, and per-call not-handled error) intact.
    code = "from pathlib import Path\nPath('/data/hello.txt').read_text()"
    with pool.checkout() as session:
        snap = session.feed_start(code)
        assert isinstance(snap, FunctionSnapshot)
        blob = snap.dump()

    with pool.checkout() as session:
        loaded_snap = session.load_snapshot(blob)
        assert isinstance(loaded_snap, FunctionSnapshot)
        assert loaded_snap.is_os_function
        assert loaded_snap.function_name == snapshot('Path.read_text')
        assert loaded_snap.args == snapshot((Path('/data/hello.txt'),))
        with pytest.raises(MontyRuntimeError) as exc_info:
            loaded_snap.resume_not_handled()
    assert exc_info.value.display(format='msg') == snapshot("Permission denied: '/data/hello.txt'")


def test_load_without_resupplied_mount_degrades_to_os_calls(pool: Monty, tmp_path: Path):
    # Mounts are host configuration serviced by the client and never part of a
    # dump. A restore that omits them is not validated — the resumed feed's
    # filesystem calls simply surface as unhandled OS calls.
    (tmp_path / 'hello.txt').write_text('hi')
    mount = MountDir(host_path=str(tmp_path), virtual_path='/data', mode='read-only')
    code = "f()\nfrom pathlib import Path\nPath('/data/hello.txt').read_text()"
    with pool.checkout() as session:
        snap = session.feed_start(code, mount=mount)
        assert isinstance(snap, FunctionSnapshot)
        blob = snap.dump()

    with pool.checkout() as session:
        loaded_snap = session.load_snapshot(blob)
        assert isinstance(loaded_snap, FunctionSnapshot)
        os_snap = loaded_snap.resume({'return_value': None})
        # without the mount, the read that a re-supplied mount would have
        # serviced surfaces as an OS-call snapshot instead
        assert isinstance(os_snap, FunctionSnapshot)
        assert os_snap.is_os_function
        assert os_snap.function_name == snapshot('Path.read_text')
        with pytest.raises(MontyRuntimeError) as exc_info:
            os_snap.resume_not_handled()
    assert exc_info.value.display(format='msg') == snapshot("Permission denied: '/data/hello.txt'")


def test_load_accepts_mount_for_idle_dump(pool: Monty, tmp_path: Path):
    # Supplying a mount to an idle dump is not validated (there is nothing to
    # compare against); it is simply unused by the restored session.
    with pool.checkout() as session:
        session.feed_run('kept = 1')
        blob = session.dump()

    mount = MountDir(host_path=str(tmp_path), virtual_path='/data', mode='read-only')
    with pool.checkout() as session:
        assert session.load_session(blob) is None
        assert session.feed_run('kept + 1', mount=mount) == snapshot(2)


def test_load_restores_idle_session(pool: Monty):
    with pool.checkout() as session:
        session.feed_run('kept = 7')
        blob = session.dump()

    with pool.checkout() as session:
        assert session.load_session(blob) is None
        assert session.feed_run('kept + 1') == snapshot(8)


def test_load_snapshot_on_idle_dump_raises(pool: Monty):
    with pool.checkout() as session:
        session.feed_run('kept = 1')
        blob = session.dump()

    with pool.checkout() as session:
        with pytest.raises(RuntimeError) as exc_info:
            session.load_snapshot(blob)
        assert str(exc_info.value) == snapshot('this dump is an idle session — use load_session() to restore it')
        # the failed load poisons the session — it is not retryable
        with pytest.raises(RuntimeError):
            session.feed_run('1 + 1')
        with pytest.raises(RuntimeError) as nested:
            session.__enter__()
        assert str(nested.value) == snapshot('session is already entered')


def test_load_idle_dump_after_a_suspended_dump_path(pool: Monty):
    # the converse mismatch: load_session() on a suspended snapshot raises
    with pool.checkout() as session:
        snap = session.feed_start('f()')
        assert isinstance(snap, FunctionSnapshot)
        blob = snap.dump()

    with pool.checkout() as session:
        with pytest.raises(RuntimeError) as exc_info:
            session.load_session(blob)
        assert str(exc_info.value) == snapshot('this dump is a suspended snapshot — use load_snapshot() to resume it')
        # the failed load poisons the session — it is not retryable
        with pytest.raises(RuntimeError):
            session.feed_run('1 + 1')


def test_load_after_feed_raises(pool: Monty):
    # load_session / load_snapshot are only valid on a fresh, undriven session.
    with pool.checkout() as session:
        blob = session.dump()
    with pool.checkout() as session:
        session.feed_run('x = 1')
        with pytest.raises(RuntimeError) as exc_info:
            session.load_snapshot(blob)
        assert str(exc_info.value) == snapshot(
            'load_session / load_snapshot is only valid on a fresh session, before any feed_run / feed_start / load_session / load_snapshot'
        )


@pytest.mark.parametrize('expression', ['lookup()', 'missing', 'await lookup()'])
async def test_async_abort_restored_snapshot(expression: str):
    async with AsyncMonty() as pool:
        async with pool.checkout() as session:
            snap = await session.feed_start(f'x = 41\nx = {expression}')
            if expression.startswith('await'):
                assert isinstance(snap, AsyncFunctionSnapshot)
                snap = await snap.resume({'future': ...})
                assert isinstance(snap, AsyncFutureSnapshot)
            assert not isinstance(snap, MontyComplete)
            state = snap.dump()
        async with pool.checkout() as session:
            restored = await session.load_snapshot(state)
            assert not isinstance(restored, MontyComplete)
            unused = restored.abort()
            unused.close()
            assert await restored.abort() is None
            saved = await session.dump()
        async with pool.checkout() as session:
            await session.load_session(saved)
            assert await session.feed_run('x + 1') == snapshot(42)


@pytest.mark.parametrize('abort', [True, False])
async def test_async_snapshot_cannot_drive_a_new_checkout(abort: bool):
    calls: list[int] = []
    async with AsyncMonty() as pool:
        session = pool.checkout()
        async with session:
            stale = await session.feed_start('old(1)', external_lookup={'old': calls.append})
            assert isinstance(stale, AsyncFunctionSnapshot)
            operation = stale.abort() if abort else stale.resume_auto()
        async with session:
            current = await session.feed_start('current()')
            assert isinstance(current, AsyncFunctionSnapshot)
            with pytest.raises(RuntimeError) as exc_info:
                await operation
            assert str(exc_info.value) == snapshot('this checkout has already been finished')
            assert calls == snapshot([])
            done = await current.resume({'return_value': 42})
            assert isinstance(done, MontyComplete)
            assert done.output == snapshot(42)


@pytest.mark.parametrize('expression', ['f()', 'missing', 'await f()'])
async def test_unstarted_resume_cannot_grant_methods(expression: str):
    async with AsyncMonty() as pool, pool.checkout() as session:
        snap = await session.feed_start(expression, inputs={'Counter': ClassType(_Counter)})
        answer = ClassType(_Counter, allowed_methods={'read'})
        if expression == 'await f()':
            assert isinstance(snap, AsyncFunctionSnapshot)
            snap = await snap.resume({'future': ...})
            assert isinstance(snap, AsyncFutureSnapshot)
            unused = snap.resume({snap.pending_call_ids[0]: {'return_value': answer}})
        elif isinstance(snap, AsyncNameLookupSnapshot):
            unused = snap.resume(value=answer)
        else:
            assert isinstance(snap, AsyncFunctionSnapshot)
            unused = snap.resume({'return_value': answer})
        unused.close()
        await snap.abort()
        with pytest.raises(MontyRuntimeError) as exc_info:
            await session.feed_run('Counter.read()')
        assert str(exc_info.value) == snapshot("AttributeError: type object '_Counter' has no attribute 'read'")


async def test_abort_releases_host_answers_and_preserves_session():
    finished = asyncio.Event()

    async def fetch() -> int:
        finished.set()
        return 12

    async with AsyncMonty() as pool:
        session = pool.checkout()
        async with session:
            snap = await session.feed_start('x = 42\npending = fetch()\npause()', external_lookup={'fetch': fetch})
            assert isinstance(snap, AsyncFunctionSnapshot)
            pause = await snap.resume_auto()
            assert isinstance(pause, AsyncFunctionSnapshot)
            await pause.abort()
            await asyncio.wait_for(finished.wait(), timeout=5)
            state = await session.dump()
        async with session:
            await session.load_session(state)
            with pytest.raises(MontyRuntimeError) as exc_info:
                await session.feed_run('await pending')
            assert str(exc_info.value) == snapshot('RuntimeError: the feed ended before this future resolved')
            assert await session.feed_run('x') == snapshot(42)


async def test_snapshot_dump_does_not_wait_for_async_abort():
    async with AsyncMonty() as pool, pool.checkout() as session:
        snap = await session.feed_start('x = 41\nx = f()')
        assert isinstance(snap, AsyncFunctionSnapshot)
        abort = asyncio.create_task(snap.abort())
        await asyncio.sleep(0)
        # Keep the event loop from polling the abort while dump runs. A thread
        # lets the test time out and release the checkout if dump blocks.
        with ThreadPoolExecutor(max_workers=1) as executor:
            try:
                with pytest.raises(RuntimeError) as exc_info:
                    executor.submit(snap.dump).result(timeout=5)
                assert str(exc_info.value) == snapshot('cannot dump a snapshot that has already been aborted')
            finally:
                await abort
        assert await session.feed_run('x + 1') == snapshot(42)


async def test_async_function_call_suspends_then_completes():
    async with AsyncMonty() as pool:
        async with pool.checkout() as session:
            snap = await session.feed_start('x = add(2, 3)\nx * 10')
            assert isinstance(snap, AsyncFunctionSnapshot)
            assert snap.function_name == snapshot('add')
            done = await snap.resume({'return_value': 5})
            assert isinstance(done, MontyComplete)
            assert done.output == snapshot(50)


async def test_async_future_mechanism():
    async with AsyncMonty() as pool:
        async with pool.checkout() as session:
            code = 'import asyncio\nasync def main():\n    return await go()\nasyncio.run(main())'
            snap = await session.feed_start(code)
            assert isinstance(snap, AsyncFunctionSnapshot)
            call_id = snap.call_id
            nxt = await snap.resume({'future': ...})
            assert isinstance(nxt, AsyncFutureSnapshot)
            assert nxt.pending_call_ids == [call_id]
            done = await nxt.resume({call_id: {'return_value': 99}})
            assert isinstance(done, MontyComplete)
            assert done.output == snapshot(99)


async def test_async_dump_load_round_trip():
    async with AsyncMonty() as pool:
        async with pool.checkout() as session:
            await session.feed_start('y = fetch()\ny + 1')
            blob = await session.dump()

        async with pool.checkout() as session:
            loaded_snap = await session.load_snapshot(blob)
            assert isinstance(loaded_snap, AsyncFunctionSnapshot)
            done = await loaded_snap.resume({'return_value': 41})
            assert isinstance(done, MontyComplete)
            assert done.output == snapshot(42)


# =============================================================================
# resume_auto: answer each suspension from the captured external_lookup / os
# =============================================================================


def _add(a: int, b: int) -> int:
    return a + b


def test_resume_auto_function_call(session: MontySession):
    snap = session.feed_start('add(2, 3) * 10', external_lookup={'add': _add})
    assert isinstance(snap, FunctionSnapshot)
    done = snap.resume_auto()
    assert isinstance(done, MontyComplete)
    assert done.output == snapshot(50)


def test_resume_auto_loop(session: MontySession):
    # the headline pattern: drive the whole snippet with resume_auto, mixing a
    # name lookup (`base`) and repeated external calls (`add`)
    code = 'total = base\nfor i in [1, 2]:\n    total = add(total, i)\ntotal'
    external_lookup = {'base': 10, 'add': _add}
    snap: Any = session.feed_start(code, external_lookup=external_lookup)
    steps = 0
    while not isinstance(snap, MontyComplete):
        snap = snap.resume_auto()
        steps += 1
    assert snap.output == snapshot(13)
    # one NameLookup(base) + two FunctionCall(add) suspensions
    assert steps == snapshot(3)


def test_resume_auto_name_lookup(session: MontySession):
    snap = session.feed_start('missing + 1', external_lookup={'missing': 41})
    assert isinstance(snap, NameLookupSnapshot)
    done = snap.resume_auto()
    assert isinstance(done, MontyComplete)
    assert done.output == snapshot(42)


def test_resume_auto_missing_name_raises_name_error(session: MontySession):
    # no entry for `missing` in the (empty) lookup — the name stays undefined,
    # so the sandbox raises NameError, exactly as feed_run would
    snap = session.feed_start('missing + 1', external_lookup={})
    assert isinstance(snap, NameLookupSnapshot)
    with pytest.raises(MontyRuntimeError) as exc_info:
        snap.resume_auto()
    assert exc_info.value.display(format='msg') == snapshot("name 'missing' is not defined")


def test_resume_auto_function_not_in_lookup(session: MontySession):
    # a called name absent from the lookup resolves to NotFound, so the sandbox
    # raises NameError for the call target
    snap = session.feed_start('add(2, 3)', external_lookup={})
    assert isinstance(snap, FunctionSnapshot)
    with pytest.raises(MontyRuntimeError) as exc_info:
        snap.resume_auto()
    assert exc_info.value.display(format='msg') == snapshot("name 'add' is not defined")


def test_resume_auto_os_call_without_handler(session: MontySession):
    # no os handler was captured, so resume_auto answers an OS call with monty's
    # default unhandled-OS error, which the snippet catches
    code = (
        'from pathlib import Path\n'
        'try:\n'
        "    Path('/etc/secret').read_text()\n"
        "    r = 'unexpected'\n"
        'except Exception as e:\n'
        '    r = type(e).__name__\n'
        'r'
    )
    snap = session.feed_start(code)
    assert isinstance(snap, FunctionSnapshot)
    assert snap.is_os_function == snapshot(True)
    done = snap.resume_auto()
    assert isinstance(done, MontyComplete)
    assert done.output == snapshot('PermissionError')


def test_resume_auto_after_manual_resume(session: MontySession):
    # the captured external_lookup persists across snapshots: a manual resume
    # then a resume_auto on the next snapshot both share it
    code = 'a = first()\nb = second()\na + b'
    snap = session.feed_start(code, external_lookup={'second': lambda: 20})
    assert isinstance(snap, FunctionSnapshot)
    assert snap.function_name == snapshot('first')
    nxt = snap.resume({'return_value': 5})
    assert isinstance(nxt, FunctionSnapshot)
    assert nxt.function_name == snapshot('second')
    done = nxt.resume_auto()
    assert isinstance(done, MontyComplete)
    assert done.output == snapshot(25)


def test_resume_auto_double_call_raises(session: MontySession):
    snap = session.feed_start('add(1, 2)', external_lookup={'add': _add})
    assert isinstance(snap, FunctionSnapshot)
    snap.resume_auto()
    with pytest.raises(RuntimeError) as exc_info:
        snap.resume_auto()
    assert str(exc_info.value) == snapshot('snapshot has already been resumed')


def test_sync_future_snapshot_resume_auto_raises(session: MontySession):
    # a sync session cannot drive coroutine externals: resume_auto on a
    # FutureSnapshot raises without consuming it, so manual resolution still works
    code = 'import asyncio\nasync def main():\n    return await go()\nasyncio.run(main())'
    snap = session.feed_start(code)
    assert isinstance(snap, FunctionSnapshot)
    call_id = snap.call_id
    fut = snap.resume({'future': ...})
    assert isinstance(fut, FutureSnapshot)
    with pytest.raises(RuntimeError) as exc_info:
        fut.resume_auto()
    assert str(exc_info.value) == snapshot('async external functions require AsyncMonty')
    done = fut.resume({call_id: {'return_value': 7}})
    assert isinstance(done, MontyComplete)
    assert done.output == snapshot(7)


def test_sync_resume_auto_coroutine_external_raises(pool: Monty):
    # a coroutine external in a sync session is a hard error; it poisons the
    # checkout, so use a dedicated one rather than the shared `session` fixture
    async def go(a: int, b: int) -> int:
        return a + b

    with pool.checkout() as session:
        snap = session.feed_start('add(1, 2)', external_lookup={'add': go})
        assert isinstance(snap, FunctionSnapshot)
        with pytest.raises(RuntimeError) as exc_info:
            snap.resume_auto()
        assert str(exc_info.value) == snapshot('async external functions require AsyncMonty')
        # the discarded checkout is not reusable
        with pytest.raises(RuntimeError):
            session.feed_run('1 + 1')


def test_sync_resume_auto_coroutine_os_callback_raises(pool: Monty):
    # as for a coroutine external: the sync session has no event loop to run it on
    async def handle_os(**_: Any) -> str:
        return 'file body'

    with pool.checkout() as session:
        snap = session.feed_start("from pathlib import Path\nPath('/data/x').read_text()", os=handle_os)
        assert isinstance(snap, FunctionSnapshot)
        with pytest.raises(RuntimeError) as exc_info:
            snap.resume_auto()
        assert str(exc_info.value) == snapshot('async os callbacks require AsyncMonty')
        # the discarded checkout is not reusable
        with pytest.raises(RuntimeError):
            session.feed_run('1 + 1')


def test_load_snapshot_resume_auto_with_external_lookup(pool: Monty):
    with pool.checkout() as session:
        snap = session.feed_start('y = fetch()\ny + 1')
        assert isinstance(snap, FunctionSnapshot)
        blob = snap.dump()

    with pool.checkout() as session:
        loaded = session.load_snapshot(blob, external_lookup={'fetch': lambda: 41})
        assert isinstance(loaded, FunctionSnapshot)
        done = loaded.resume_auto()
        assert isinstance(done, MontyComplete)
        assert done.output == snapshot(42)


async def test_async_resume_auto_sync_external():
    async with AsyncMonty() as pool:
        async with pool.checkout() as session:
            snap = await session.feed_start('add(2, 3) * 10', external_lookup={'add': _add})
            assert isinstance(snap, AsyncFunctionSnapshot)
            done = await snap.resume_auto()
            assert isinstance(done, MontyComplete)
            assert done.output == snapshot(50)


async def test_async_resume_auto_coroutine_external():
    async def go() -> int:
        return 99

    code = 'import asyncio\nasync def main():\n    return await go()\nasyncio.run(main())'
    async with AsyncMonty() as pool:
        async with pool.checkout() as session:
            snap = await session.feed_start(code, external_lookup={'go': go})
            assert isinstance(snap, AsyncFunctionSnapshot)
            assert snap.allow_eager_await
            done = await snap.resume_auto()
            assert isinstance(done, MontyComplete)
            assert done.output == snapshot(99)


async def test_async_resume_auto_awaits_asyncio_sleep_eagerly():
    """An `asyncio.sleep` awaited at once is settled in place, with no future snapshot."""
    waited: list[float] = []

    async def handle_os(*, name: OsFunction, args: tuple[Any, ...], **_: Any) -> None:
        waited.append(args[0])
        await asyncio.sleep(args[0])

    async with AsyncMonty() as pool:
        async with pool.checkout(os_policy={'sleep': 'call_host'}) as session:
            snap = await session.feed_start("import asyncio\nawait asyncio.sleep(0.001, 'woken')", os=handle_os)
            assert isinstance(snap, AsyncFunctionSnapshot)
            assert snap.is_os_function
            assert snap.allow_eager_await
            done = await snap.resume_auto()
            assert isinstance(done, MontyComplete)
            assert done.output == snapshot('woken')
            assert waited == snapshot([0.001])


async def test_async_resume_auto_sync_os_callback():
    def handle_os(*, name: OsFunction, **_: Any) -> str:
        assert name == 'Path.read_text'
        return 'file body'

    async with AsyncMonty() as pool:
        async with pool.checkout() as session:
            snap = await session.feed_start("from pathlib import Path\nPath('/data/x').read_text()", os=handle_os)
            assert isinstance(snap, AsyncFunctionSnapshot)
            assert snap.is_os_function
            done = await snap.resume_auto()
            assert isinstance(done, MontyComplete)
            assert done.output == snapshot('file body')


async def test_async_resume_auto_coroutine_os_callback_is_awaited_as_a_value():
    """The sandbox does not await `Path.read_text`, so the coroutine settles before it resumes."""

    async def handle_os(*, name: OsFunction, **_: Any) -> str:
        assert name == 'Path.read_text'
        await asyncio.sleep(0.001)
        return 'file body'

    async with AsyncMonty() as pool:
        async with pool.checkout() as session:
            snap = await session.feed_start("from pathlib import Path\nPath('/data/x').read_text()", os=handle_os)
            assert isinstance(snap, AsyncFunctionSnapshot)
            assert not snap.allow_eager_await
            done = await snap.resume_auto()
            assert isinstance(done, MontyComplete)
            assert done.output == snapshot('file body')


async def test_async_resume_auto_gathered_asyncio_sleeps_are_futures():
    """With sibling tasks to run, each sleep is spawned and delivered by the future snapshot."""
    started: list[float] = []

    async def handle_os(*, name: OsFunction, args: tuple[Any, ...], **_: Any) -> None:
        assert name == 'asyncio.sleep'
        started.append(args[0])
        await asyncio.sleep(args[0])

    code = "import asyncio\nawait asyncio.gather(asyncio.sleep(0.002, 'a'), asyncio.sleep(0.001, 'b'))"
    async with AsyncMonty() as pool:
        async with pool.checkout(os_policy={'sleep': 'call_host'}) as session:
            snap: Any = await session.feed_start(code, os=handle_os)
            kinds: list[str] = []
            while not isinstance(snap, MontyComplete):
                kinds.append(type(snap).__name__)
                assert not getattr(snap, 'allow_eager_await', False)
                snap = await snap.resume_auto()
            assert snap.output == snapshot(['a', 'b'])
            assert started == snapshot([0.002, 0.001])
            # one or two future snapshots follow, depending on whether the sleeps finish together
            assert kinds[:3] == snapshot(['AsyncFunctionSnapshot', 'AsyncFunctionSnapshot', 'AsyncFutureSnapshot'])


async def test_async_allow_eager_await_survives_snapshot_restore():
    """A restored call retains eager eligibility and finishes without a future suspension."""

    async def go() -> list[int]:
        return [42]

    async with AsyncMonty() as pool:
        async with pool.checkout() as session:
            snap = await session.feed_start('await go()', external_lookup={'go': go})
            assert isinstance(snap, AsyncFunctionSnapshot)
            blob = snap.dump()
        async with pool.checkout() as session:
            restored = await session.load_snapshot(blob, external_lookup={'go': go})
            assert isinstance(restored, AsyncFunctionSnapshot)
            assert restored.allow_eager_await
            done = await restored.resume_auto()
            assert isinstance(done, MontyComplete)
            assert done.output == [42]


async def test_async_resume_auto_multiple_pending_coroutines():
    async def go(n: int) -> int:
        return n * 10

    code = 'import asyncio\nasync def main():\n    return await asyncio.gather(go(1), go(2))\nasyncio.run(main())'
    async with AsyncMonty() as pool:
        async with pool.checkout() as session:
            snap: Any = await session.feed_start(code, external_lookup={'go': go})
            while not isinstance(snap, MontyComplete):
                snap = await snap.resume_auto()
            assert snap.output == snapshot([10, 20])


@pytest.mark.parametrize('automatic', [False, True])
@pytest.mark.parametrize('is_function', [False, True])
async def test_unstarted_resume_does_not_claim_snapshot(is_function: bool, automatic: bool):
    async with AsyncMonty() as pool, pool.checkout() as session:
        if is_function:
            snap = await session.feed_start('f()', external_lookup={'f': lambda: 42})
            assert isinstance(snap, AsyncFunctionSnapshot)
            pending = snap.resume_auto() if automatic else snap.resume({'return_value': 41})
        else:
            snap = await session.feed_start('x', external_lookup={'x': 42})
            assert isinstance(snap, AsyncNameLookupSnapshot)
            pending = snap.resume_auto() if automatic else snap.resume(value=41)
        pending.close()
        done = await snap.resume_auto()
        assert isinstance(done, MontyComplete)
        assert done.output == snapshot(42)


async def test_async_resume_auto_name_lookup():
    async with AsyncMonty() as pool:
        async with pool.checkout() as session:
            snap = await session.feed_start('missing + 1', external_lookup={'missing': 41})
            assert isinstance(snap, AsyncNameLookupSnapshot)
            done = await snap.resume_auto()
            assert isinstance(done, MontyComplete)
            assert done.output == snapshot(42)


@pytest.mark.parametrize('restore', [False, True])
async def test_async_future_snapshot_resume_auto_rejection_preserves_manual_resume(restore: bool):
    # a restored FutureSnapshot's coroutines lived in the previous process, so
    # resume_auto has nothing to await and errors — resolve it manually instead
    code = 'import asyncio\nasync def main():\n    return await go()\nasyncio.run(main())'
    async with AsyncMonty() as pool:
        async with pool.checkout() as session:
            snap = await session.feed_start(code)
            assert isinstance(snap, AsyncFunctionSnapshot)
            fut = await snap.resume({'future': ...})
            assert isinstance(fut, AsyncFutureSnapshot)
            blob = fut.dump()

        async with pool.checkout() as session:
            if restore:
                loaded = await session.load_snapshot(blob)
            else:
                snap = await session.feed_start(code)
                assert isinstance(snap, AsyncFunctionSnapshot)
                loaded = await snap.resume({'future': ...})
            assert isinstance(loaded, AsyncFutureSnapshot)
            (call_id,) = loaded.pending_call_ids
            retry_blob = loaded.dump()
            for _ in range(2):
                with pytest.raises(RuntimeError) as exc_info:
                    await loaded.resume_auto()
                assert str(exc_info.value) == snapshot('No pending async tasks but ResolveFutures requested')
                retry_blob = loaded.dump()

            abandoned = loaded.resume({call_id: {'return_value': 41}})
            abandoned.close()
            done = await loaded.resume({call_id: {'return_value': 40}})
            assert isinstance(done, MontyComplete)
            assert done.output == snapshot(40)
            with pytest.raises(RuntimeError) as exc_info:
                await loaded.resume({call_id: {'return_value': 41}})
            assert str(exc_info.value) == snapshot('snapshot has already been resumed')
            with pytest.raises(RuntimeError) as exc_info:
                loaded.dump()
            assert str(exc_info.value) == snapshot('cannot dump a snapshot that has already been resumed')
            assert await session.feed_run('1 + 1') == snapshot(2)

        async with pool.checkout() as session:
            retry = await session.load_snapshot(retry_blob)
            assert isinstance(retry, AsyncFutureSnapshot)
            done = await retry.resume({call_id: {'return_value': 42}})
            assert isinstance(done, MontyComplete)
            assert done.output == snapshot(42)


async def test_closed_future_snapshot_does_not_wait_for_host_work():
    release = asyncio.Event()
    async with AsyncMonty() as pool:
        async with pool.checkout() as session:
            code = 'import asyncio\nawait asyncio.gather(go(), go())'
            snap = await session.feed_start(code, external_lookup={'go': release.wait})
            while isinstance(snap, AsyncFunctionSnapshot):
                snap = await asyncio.wait_for(snap.resume_auto(), timeout=5)
            assert isinstance(snap, AsyncFutureSnapshot)
        try:
            with pytest.raises(RuntimeError) as exc_info:
                await asyncio.wait_for(snap.resume_auto(), timeout=5)
            assert str(exc_info.value) == snapshot('this checkout has already been finished')
        finally:
            release.set()


@pytest.mark.parametrize('competing', ['resume', 'resume_auto', 'abort'])
async def test_async_future_snapshot_resume_auto_claims_once(competing: str):
    release = asyncio.Event()
    calls: list[int] = []

    async def go(n: int) -> int:
        calls.append(n)
        await release.wait()
        return n * 10

    code = 'import asyncio\nasync def main():\n    return await asyncio.gather(go(1), go(2))\nasyncio.run(main())'
    async with AsyncMonty() as pool:
        async with pool.checkout() as session:
            snap: Any = await session.feed_start(code, external_lookup={'go': go})
            while isinstance(snap, AsyncFunctionSnapshot):
                snap = await asyncio.wait_for(snap.resume_auto(), timeout=10)
            assert isinstance(snap, AsyncFutureSnapshot)
            abandoned = snap.resume_auto()
            abandoned.close()
            pending = asyncio.create_task(snap.resume_auto())
            await asyncio.sleep(0)
            try:
                with pytest.raises(RuntimeError) as exc_info:
                    if competing == 'abort':
                        await asyncio.wait_for(snap.abort(), timeout=10)
                    elif competing == 'resume_auto':
                        await asyncio.wait_for(snap.resume_auto(), timeout=10)
                    else:
                        await asyncio.wait_for(
                            snap.resume({snap.pending_call_ids[0]: {'return_value': 99}}), timeout=10
                        )
                assert str(exc_info.value) == snapshot('snapshot has already been resumed')
            finally:
                release.set()
            result = await asyncio.wait_for(pending, timeout=10)
            while isinstance(result, AsyncFutureSnapshot):
                result = await asyncio.wait_for(result.resume_auto(), timeout=10)
            assert isinstance(result, MontyComplete)
            assert result.output == snapshot([10, 20])
            assert sorted(calls) == snapshot([1, 2])
            assert await session.feed_run('1 + 1') == snapshot(2)
