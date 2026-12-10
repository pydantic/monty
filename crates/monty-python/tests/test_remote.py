"""`AsyncMontyRemote` tests.

These drive the remote transport end-to-end against the `scripts/grpc_relay.py`
relay, which bridges each session stream to a real `monty subprocess` child
(it only translates framing, so the actual protocol work is done by the real
binary). This is the same shape as a production relay, minus the remote
network hop — it exercises the dial, the gRPC send/recv path, inputs, and async
external-function suspension through the public Python class.
"""

from __future__ import annotations

import asyncio
import datetime
import importlib.util
import struct
import sys
import time
from collections.abc import AsyncGenerator, AsyncIterator, Callable
from contextlib import aclosing, asynccontextmanager
from contextvars import ContextVar
from pathlib import Path
from types import MappingProxyType, ModuleType
from typing import Any

import anyio
import grpc
import pytest
from grpc import aio
from inline_snapshot import snapshot

from pydantic_monty import (
    AsyncMontyRemote,
    AsyncMontyWebsocket,  # pyright: ignore[reportDeprecated]
    ExternalModule,
    MontyConfigurationError,
    MontyConnectError,
    MontyDisconnectError,
    MontyError,
    MontyRefusedError,
    MontyRuntimeError,
    MontyShutdown,
)
from pydantic_monty._binary import find_monty_binary

_RELAY_SCRIPT = Path(__file__).resolve().parents[3] / 'scripts' / 'grpc_relay.py'


@pytest.fixture
async def relay_url() -> AsyncIterator[str]:
    """Starts the relay script on an ephemeral port and yields its `http://` URL.

    Runs the script as a subprocess, the way it ships, and reads back the URL
    it prints once listening.
    """
    relay = await asyncio.create_subprocess_exec(
        sys.executable,
        str(_RELAY_SCRIPT),
        '--port',
        '0',
        '--monty-bin',
        find_monty_binary(),
        stdout=asyncio.subprocess.PIPE,
    )
    assert relay.stdout is not None
    try:
        line = await asyncio.wait_for(relay.stdout.readline(), timeout=30)
        url = line.decode().strip()
        assert url.startswith('http://'), f'relay did not announce a URL, got {url!r}'
        yield url
    finally:
        relay.terminate()
        await relay.wait()


@pytest.fixture
async def relay_url_capturing_metadata() -> AsyncIterator[tuple[str, list[dict[str, str]]]]:
    """Serves the relay's bridge in-process on an ephemeral port and yields its
    `http://` URL plus the request metadata of every stream it receives.

    The same bridge as `relay_url` (each stream gets a real `monty subprocess`
    child), hosted here so the behaviour can record what each dial sent.
    """
    relay = _load_relay_script()
    monty_bin = find_monty_binary()
    captured: list[dict[str, str]] = []

    async def behaviour(
        requests: AsyncIterator[bytes], context: aio.ServicerContext[bytes, bytes]
    ) -> AsyncIterator[bytes]:
        captured.append({key: value for key, value in context.invocation_metadata() or () if isinstance(value, str)})
        async with aclosing(relay.relay_behaviour(monty_bin)(requests, context)) as events:
            async for event in events:
                yield event

    async with _reaping_children(relay):
        server, url = await relay.start_server(relay.SessionHandler(behaviour), '127.0.0.1', 0)
        try:
            yield url, captured
        finally:
            await server.stop(None)


@pytest.fixture
async def storing_url() -> AsyncIterator[str]:
    """Serves a fake of a server that stores sessions, bridging each stream to a
    real `monty subprocess` child.

    It names the session on the reply to its first request and to `Load`, and the
    second request of the first stream is not run: the child is dumped, its state kept
    under the session's ID, and the request answered with `ShutdownDump` naming
    that ID. A later `Load` of the ID gives the child the stored state.
    """
    storing = _StoringServer(find_monty_binary())
    async with _reaping_children(storing.relay):
        server, url = await storing.relay.start_server(storing.relay.SessionHandler(storing.handle), '127.0.0.1', 0)
        try:
            yield url
        finally:
            await server.stop(None)


async def test_pool_exit_keeps_credentials_alive_until_server_close():
    """Pool exit preserves a temporary grant while the server finishes a departed stream."""
    relay = _load_relay_script()
    credential_live = True
    parking_started = anyio.Event()
    allow_validation = anyio.Event()
    lifetime_ended = anyio.Event()
    authorized: list[bool] = []

    async def behaviour(
        requests: AsyncIterator[bytes], context: aio.ServicerContext[bytes, bytes]
    ) -> AsyncIterator[bytes]:
        """Hold the server's final credential check behind an explicit gate."""

        async def until_close() -> AsyncIterator[bytes]:
            """Read the request EOF before checking the synthetic grant."""
            async for request in requests:
                yield request
            parking_started.set()
            await allow_validation.wait()
            authorized.append(credential_live)

        async with aclosing(relay.relay_behaviour(find_monty_binary())(until_close(), context)) as events:
            async for event in events:
                yield event

    async def session_lifetime(url: str) -> None:
        """Revoke the grant after both SDK contexts have exited."""
        nonlocal credential_live
        try:
            async with AsyncMontyRemote(url, max_processes=1) as pool, pool.checkout() as session:
                assert await session.feed_run('6 * 7') == snapshot(42)
        finally:
            credential_live = False
            lifetime_ended.set()

    async with _reaping_children(relay):
        server, url = await relay.start_server(relay.SessionHandler(behaviour), '127.0.0.1', 0)
        try:
            with anyio.fail_after(5):
                async with anyio.create_task_group() as tasks:
                    tasks.start_soon(session_lifetime, url)
                    await parking_started.wait()
                    try:
                        with anyio.move_on_after(0.05):
                            await lifetime_ended.wait()
                        assert lifetime_ended.is_set() == snapshot(False)
                    finally:
                        allow_validation.set()
                assert authorized == snapshot([True])
                assert credential_live == snapshot(False)
        finally:
            await server.stop(None)


@asynccontextmanager
async def _reaping_children(relay: ModuleType) -> AsyncGenerator[list[asyncio.subprocess.Process]]:
    """Records every child `relay.spawn_child` starts, yielding the list, and reaps
    any still running on exit.

    `server.stop(None)` can return before an aborted stream's handler has run its
    `finally`: grpc does not close a generator it was sending from. Its child would
    then be reaped only when that generator is collected, warning in a later test.
    """
    spawned: list[asyncio.subprocess.Process] = []
    spawn_child = relay.spawn_child

    async def recording_spawn(monty_bin: str) -> asyncio.subprocess.Process:
        child = await spawn_child(monty_bin)
        spawned.append(child)
        return child

    setattr(relay, 'spawn_child', recording_spawn)
    try:
        yield spawned
    finally:
        for child in spawned:
            await relay.reap(child)


_LENGTH_PREFIX = struct.Struct('<I')
# `ClientRequest.kind` and `WorkerEvent.kind` field numbers, from `monty.proto`
_REQUEST_CONFIGURE, _REQUEST_DUMP, _REQUEST_LOAD = 1, 7, 8
# `Configure.first`'s `Load` arm
_CONFIGURE_LOAD = 16
_EVENT_PRINT, _EVENT_DUMP_RESULT, _EVENT_OK, _EVENT_SHUTDOWN = 1, 9, 10, 12
# `WorkerEvent.kind` arms own the tags below this; the message-level fields start here
_FIRST_EVENT_FIELD = 20
_EVENT_SESSION_ID = 28


class _StoringServer:
    """The fake behind `storing_url`; see the fixture."""

    def __init__(self, monty_bin: str) -> None:
        self.monty_bin = monty_bin
        self.relay = _load_relay_script()
        self.records: dict[bytes, bytes] = {}
        self.minted = 0
        self.streams = 0

    def _mint(self) -> bytes:
        self.minted += 1
        return f'sess-{self.minted}'.encode()

    async def handle(
        self, requests: AsyncIterator[bytes], context: aio.ServicerContext[bytes, bytes]
    ) -> AsyncIterator[bytes]:
        await context.send_initial_metadata(())  # admit the stream; see `admit` in the relay script
        self.streams += 1
        # request 1 is the `Configure`, carrying the first feed; the first stream parks the next
        drain_at = 2 if self.streams == 1 else None
        child = await self.relay.spawn_child(self.monty_bin)
        assert child.stdin is not None and child.stdout is not None
        stdin, stdout = child.stdin, child.stdout

        async def to_child(frame: bytes) -> None:
            stdin.write(_LENGTH_PREFIX.pack(len(frame)) + frame)
            await stdin.drain()

        async def from_child() -> bytes:
            (length,) = _LENGTH_PREFIX.unpack(await stdout.readexactly(_LENGTH_PREFIX.size))
            return await stdout.readexactly(length)

        session_id: bytes | None = None
        request_count = 0
        try:
            async for message in requests:
                request_count += 1
                fields = _proto_fields(message)
                if request_count == drain_at:
                    # park: dump the idle child, keep its state under the ID,
                    # and tell the client the request did not run
                    assert session_id is not None
                    await to_child(_bytes_field(_REQUEST_DUMP, b''))
                    reply = _proto_fields(await from_child())
                    self.records[session_id] = _proto_fields(reply[_EVENT_DUMP_RESULT])[1]
                    yield _bytes_field(_EVENT_SHUTDOWN, _bytes_field(1, session_id))
                    return
                # a `Load` comes alone or as the first request a `Configure` carries
                configure = fields.get(_REQUEST_CONFIGURE)
                load = fields.get(_REQUEST_LOAD)
                if load is None and configure is not None:
                    load = _proto_fields(configure).get(_CONFIGURE_LOAD)
                names = request_count == 1 or load is not None
                if load is not None:
                    # the child loads the stored bytes the ID stands for
                    stored = _bytes_field(1, self.records[_proto_fields(load)[1]])
                    if configure is None:
                        message = _bytes_field(_REQUEST_LOAD, stored)
                    else:
                        # a repeated message field merges into the first, so this `Load` replaces its state
                        message = _bytes_field(_REQUEST_CONFIGURE, configure + _bytes_field(_CONFIGURE_LOAD, stored))
                await to_child(message)
                while True:
                    reply = await from_child()
                    kind = min(field for field in _proto_fields(reply) if field < _FIRST_EVENT_FIELD)
                    if kind != _EVENT_PRINT and names:
                        session_id = self._mint()
                        reply += _bytes_field(_EVENT_SESSION_ID, session_id)
                    yield reply
                    if kind != _EVENT_PRINT:
                        break
        finally:
            await self.relay.reap(child)


def _proto_fields(buf: bytes) -> dict[int, Any]:
    """The top-level fields of one protobuf message, keyed by field number: an int
    for a varint, the bytes for a length-delimited field, and fixed-width values
    as raw bytes. Only what the fake needs, so a repeated field keeps its last value."""
    fields: dict[int, Any] = {}
    i = 0
    while i < len(buf):
        key, i = _varint(buf, i)
        field, wire_type = key >> 3, key & 7
        if wire_type == 0:
            fields[field], i = _varint(buf, i)
        elif wire_type == 2:
            length, i = _varint(buf, i)
            fields[field] = buf[i : i + length]
            i += length
        elif wire_type == 1:
            fields[field] = buf[i : i + 8]
            i += 8
        elif wire_type == 5:
            fields[field] = buf[i : i + 4]
            i += 4
        else:
            raise ValueError(f'unsupported wire type {wire_type}')
    return fields


def _varint(buf: bytes, i: int) -> tuple[int, int]:
    value = shift = 0
    while True:
        byte = buf[i]
        i += 1
        value |= (byte & 0x7F) << shift
        if not byte & 0x80:
            return value, i
        shift += 7


def _encode_varint(value: int) -> bytes:
    out = bytearray()
    while value > 0x7F:
        out.append(value & 0x7F | 0x80)
        value >>= 7
    out.append(value)
    return bytes(out)


def _bytes_field(field: int, data: bytes) -> bytes:
    return _encode_varint(field << 3 | 2) + _encode_varint(len(data)) + data


def _load_relay_script() -> ModuleType:
    """Imports `scripts/grpc_relay.py`, which is a standalone script, not a package."""
    spec = importlib.util.spec_from_file_location('grpc_relay', _RELAY_SCRIPT)
    assert spec is not None and spec.loader is not None
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


async def test_feed_run_over_grpc(relay_url: str):
    async with AsyncMontyRemote(relay_url, request_timeout=30.0) as pool:
        async with pool.checkout() as session:
            assert await session.feed_run('1 + 1') == snapshot(2)
            # session state persists across feeds within a single checkout
            await session.feed_run('x = 21')
            assert await session.feed_run('x * 2') == snapshot(42)


def test_websocket_name_is_an_alias():
    """The former name still resolves to the same class."""
    assert AsyncMontyWebsocket is AsyncMontyRemote  # pyright: ignore[reportDeprecated]


async def test_websocket_urls_are_accepted(relay_url: str):
    """A `ws://` URL kept from the WebSocket days dials the same server over gRPC."""
    async with AsyncMontyRemote('ws://' + relay_url.removeprefix('http://'), request_timeout=30.0) as pool:
        async with pool.checkout() as session:
            assert await session.feed_run('1 + 1') == snapshot(2)


async def test_inputs_and_async_external_function_over_grpc(relay_url: str):
    # exercises an external-function suspension being driven over the stream
    async def double(x: int) -> int:
        return x * 2

    async with AsyncMontyRemote(relay_url, request_timeout=30.0) as pool:
        async with pool.checkout() as session:
            result = await session.feed_run(
                'await double(n) + 1',
                inputs={'n': 20},
                external_lookup={'double': double},
            )
    assert result == snapshot(41)


async def test_os_policy_over_grpc(relay_url: str):
    # Options must survive serialization in `Configure`.
    frozen = datetime.datetime(2024, 1, 15, 10, 30, 5, 123456)
    async with AsyncMontyRemote(relay_url, request_timeout=30.0) as pool:
        async with pool.checkout(
            os_policy={'datetime': frozen, 'sleep': 'zero', 'random_start': {'seed': 42}}
        ) as session:
            code = 'import random, time\nfrom datetime import datetime\ntime.sleep(3600)\n(datetime.now(), random.random())'
            started = time.monotonic()
            assert await session.feed_run(code) == snapshot(
                (datetime.datetime(2024, 1, 15, 10, 30, 5, 123456), 0.6394267984578837)
            )
            assert time.monotonic() - started < 5


async def test_separate_checkouts_are_isolated(relay_url: str):
    # each checkout is a fresh single-use remote worker, so state must not leak
    async with AsyncMontyRemote(relay_url, request_timeout=30.0) as pool:
        async with pool.checkout() as session:
            await session.feed_run('leaked = 123')
        async with pool.checkout() as session:
            with pytest.raises(MontyRuntimeError) as exc_info:
                await session.feed_run('leaked')
    assert exc_info.value.display(format='msg') == snapshot("name 'leaked' is not defined")


async def test_metadata_sent_per_checkout(relay_url_capturing_metadata: tuple[str, list[dict[str, str]]]):
    """`metadata` is called once per checkout, on the checking-out task,
    so it sees that task's contextvars — the `traceparent` use case."""
    url, captured = relay_url_capturing_metadata
    trace_id: ContextVar[str] = ContextVar('trace_id')
    calls = 0

    def provide_metadata() -> dict[str, str]:
        nonlocal calls
        calls += 1
        return {'traceparent': trace_id.get()}

    async def checkout_as(trace: str) -> int:
        # a task's contextvar assignment is invisible to its siblings, so distinct
        # traceparents on the two dials prove the callback ran in each checkout's own task
        trace_id.set(trace)
        async with pool.checkout() as session:
            return await session.feed_run('1 + 1')

    async with AsyncMontyRemote(url, request_timeout=30.0, metadata=provide_metadata) as pool:
        results = await asyncio.gather(checkout_as('00-aaa-111-01'), checkout_as('00-bbb-222-01'))
    assert results == snapshot([2, 2])
    assert calls == snapshot(2)
    assert sorted(metadata['traceparent'] for metadata in captured) == snapshot(['00-aaa-111-01', '00-bbb-222-01'])


async def test_connect_headers_is_a_deprecated_alias(relay_url_capturing_metadata: tuple[str, list[dict[str, str]]]):
    """The keyword's former name still delivers the metadata, with a warning; both at once is an error."""
    url, captured = relay_url_capturing_metadata
    with pytest.warns(DeprecationWarning, match='connect_headers is deprecated, pass metadata'):
        pool = AsyncMontyRemote(url, request_timeout=30.0, connect_headers=lambda: {'x-token': 'legacy'})
    async with pool:
        async with pool.checkout() as session:
            assert await session.feed_run('1 + 1') == snapshot(2)
    assert [metadata.get('x-token') for metadata in captured] == snapshot(['legacy'])
    with pytest.raises(TypeError) as exc_info:
        AsyncMontyRemote(url, metadata=lambda: {}, connect_headers=lambda: {})
    assert str(exc_info.value) == snapshot('pass metadata, not connect_headers as well')


async def test_metadata_accepts_any_mapping(relay_url_capturing_metadata: tuple[str, list[dict[str, str]]]):
    """Any `Mapping` is accepted, not just `dict`."""
    url, captured = relay_url_capturing_metadata

    def provide_metadata() -> MappingProxyType[str, str]:
        return MappingProxyType({'x-token': 't'})

    async with AsyncMontyRemote(url, request_timeout=30.0, metadata=provide_metadata) as pool:
        async with pool.checkout() as session:
            assert await session.feed_run('1 + 1') == snapshot(2)
    (metadata,) = captured
    assert metadata.get('x-token') == snapshot('t')
    # the pool names itself on every stream, ahead of tonic's own version
    assert metadata['user-agent'].startswith('monty-pool/')


def test_metadata_not_callable():
    not_callable: Any = {'x-token': 't'}
    with pytest.raises(TypeError) as exc_info:
        AsyncMontyRemote('http://127.0.0.1:9', metadata=not_callable)
    assert exc_info.value.args[0] == snapshot("'dict' object is not callable")


async def test_metadata_failure_leaves_the_pool_usable(
    relay_url_capturing_metadata: tuple[str, list[dict[str, str]]],
):
    """A failing callback checks nothing out, so the next checkout works normally."""
    url, captured = relay_url_capturing_metadata
    attempts = 0

    def provide_metadata() -> dict[str, str]:
        nonlocal attempts
        attempts += 1
        if attempts == 1:
            raise ValueError('no token yet')
        return {'x-token': 't'}

    async with AsyncMontyRemote(url, request_timeout=30.0, metadata=provide_metadata) as pool:
        with pytest.raises(ValueError) as exc_info:
            async with pool.checkout():
                pass
        async with pool.checkout() as session:
            assert await session.feed_run('1 + 1') == snapshot(2)
    assert exc_info.value.args[0] == snapshot('no token yet')
    assert [metadata.get('x-token') for metadata in captured] == snapshot(['t'])


async def test_metadata_not_called_on_an_inactive_pool():
    """The pool is checked before the callback runs, so a pool that was never
    entered raises without calling it."""
    calls = 0

    def provide_metadata() -> dict[str, str]:
        nonlocal calls
        calls += 1
        return {}

    pool = AsyncMontyRemote('http://127.0.0.1:9', metadata=provide_metadata)
    with pytest.raises(RuntimeError) as exc_info:
        async with pool.checkout():
            pass
    assert exc_info.value.args[0] == snapshot(
        'the pool is not active — enter the Monty / AsyncMonty context manager first'
    )
    assert calls == snapshot(0)


def raise_no_token() -> dict[str, str]:
    raise ValueError('no token available')


@pytest.mark.parametrize(
    'metadata, exc_type, message',
    [
        (
            lambda: [('x-token', 't')],
            TypeError,
            snapshot("metadata must return a mapping of str to str, got 'list'"),
        ),
        (
            lambda: {1: 't'},
            TypeError,
            snapshot("metadata must return a mapping of str to str, got 'int' header name"),
        ),
        (
            lambda: {'x-token': 1},
            TypeError,
            snapshot("metadata must return a mapping of str to str, got 'int' header value"),
        ),
        (
            lambda: {'bad header': 't'},
            MontyConfigurationError,
            snapshot('http://127.0.0.1:9: metadata entry "bad header": invalid gRPC metadata key name'),
        ),
        (
            lambda: {'x-token': 'a\nb'},
            MontyConfigurationError,
            snapshot('http://127.0.0.1:9: metadata entry "x-token" value: failed to parse metadata value'),
        ),
        (raise_no_token, ValueError, snapshot('no token available')),
        # a `str` that is not encodable — a lone surrogate — cannot become a header
        (
            lambda: {'x-token': '\udc80'},
            UnicodeEncodeError,
            snapshot("'utf-8' codec can't encode character '\\udc80' in position 0: surrogates not allowed"),
        ),
    ],
)
async def test_metadata_errors_raise_on_entry(metadata: Callable[[], Any], exc_type: type[Exception], message: str):
    """The callback runs and its result is checked as the session is entered,
    before any dial, so an unreachable URL is fine."""
    async with AsyncMontyRemote('http://127.0.0.1:9', metadata=metadata) as pool:
        with pytest.raises(exc_type) as exc_info:
            async with pool.checkout():
                pass
    assert str(exc_info.value) == message


async def test_checkout_rejects_unknown_limits():
    """`checkout()` validates its arguments up front, before any dial, like `Monty.checkout`."""
    async with AsyncMontyRemote('http://127.0.0.1:9') as pool:
        with pytest.raises(ValueError) as exc_info:
            pool.checkout(limits={'max_memroy': 10_000_000})  # pyright: ignore[reportArgumentType]
    assert exc_info.value.args[0] == snapshot(
        "unknown limits key 'max_memroy'; accepted keys are 'max_feed_duration_secs', 'max_turn_duration_secs', 'max_memory', 'gc_interval', 'max_recursion_depth', 'max_suspensions', 'max_total_sleep_secs'"
    )


async def test_an_unknown_url_scheme_is_refused():
    """Only `http`/`https` (and `ws`/`wss` as their aliases) are dialed; anything
    else would go out in plaintext, metadata included, so it is refused."""
    with pytest.raises(MontyConnectError) as exc_info:
        async with AsyncMontyRemote('grpc://127.0.0.1:9'):
            pass
    assert str(exc_info.value) == snapshot('grpc://127.0.0.1:9: unsupported URL scheme "grpc", expected http or https')


async def test_unreachable_server_fails_the_checkout():
    """Nothing is dialed until a checkout, which then reports the dial failure."""
    async with AsyncMontyRemote('http://127.0.0.1:9') as pool:
        with pytest.raises(MontyError) as exc_info:
            async with pool.checkout():
                pass
    err = exc_info.value
    assert isinstance(err, MontyConnectError)
    assert err.status_code == snapshot(None)
    assert err.status_message == snapshot(None)
    assert str(err) == f'http://127.0.0.1:9: {err.transport_error}'


async def test_plain_relay_names_no_session(relay_url: str):
    """The dev relay stores nothing, so sessions get no ID and `ephemeral` changes nothing."""
    async with AsyncMontyRemote(relay_url, request_timeout=30.0) as pool:
        for ephemeral in (None, True, False):
            async with pool.checkout(ephemeral=ephemeral) as session:
                assert await session.get_session_id() is None
                assert await session.feed_run('1 + 1') == snapshot(2)


async def test_plain_relay_ignores_profile(relay_url: str):
    """The dev relay forwards `profile` to its worker, which ignores it."""
    async with AsyncMontyRemote(relay_url, request_timeout=30.0) as pool:
        for profile in (None, 'gpu', ''):
            async with pool.checkout(profile=profile) as session:
                assert await session.feed_run('1 + 1') == snapshot(2)


async def test_loaded_session_has_no_id_on_a_plain_relay(relay_url: str):
    """Without storage `state` is dump bytes, and the loaded session gets no ID."""
    async with AsyncMontyRemote(relay_url, request_timeout=30.0) as pool:
        async with pool.checkout() as session:
            await session.feed_run('x = 20')
            dump = await session.dump()
        async with pool.checkout() as session:
            await session.load_session(dump)
            assert await session.get_session_id() is None
            assert await session.feed_run('x + 1') == snapshot(21)


async def test_auto_resume_can_be_disabled(relay_url: str):
    """Only a storing server's drain triggers a resume, so a plain relay behaves the same either way."""
    async with AsyncMontyRemote(relay_url, request_timeout=30.0, auto_resume=False) as pool:
        async with pool.checkout() as session:
            assert await session.feed_run('1 + 1') == snapshot(2)


async def test_storing_server_names_the_session_and_resumes_a_shutdown(storing_url: str):
    async with AsyncMontyRemote(storing_url, request_timeout=30.0) as pool:
        async with pool.checkout() as session:
            await session.feed_run('x = 20')
            assert await session.get_session_id() == snapshot(b'sess-1')
            # the fake parks the session instead of running this feed; the
            # client reloads the ID on a new stream and re-sends it
            assert await session.feed_run('x + 1') == snapshot(21)
        # the ID the resume adopted outlives the checkout, even when nothing
        # read it while the checkout was live
        assert await session.get_session_id() == snapshot(b'sess-2')


async def test_get_session_id_opens_the_session(storing_url: str):
    """Before any request, `get_session_id()` sends the configuration alone and waits for the ID."""
    async with AsyncMontyRemote(storing_url, request_timeout=30.0) as pool:
        async with pool.checkout() as session:
            assert await session.get_session_id() == snapshot(b'sess-1')
            assert await session.feed_run('x = 20') == snapshot(None)


async def test_get_session_id_needs_an_entered_session(storing_url: str):
    async with AsyncMontyRemote(storing_url, request_timeout=30.0) as pool:
        with pytest.raises(RuntimeError) as exc_info:
            await pool.checkout().get_session_id()
    assert exc_info.value.args[0] == snapshot(
        'get_session_id() needs an entered session: use `async with pool.checkout() as session`'
    )


async def test_session_id_property_is_deprecated(storing_url: str):
    """The property races the first request, so it warns; it still reads the ID once known."""
    async with AsyncMontyRemote(storing_url, request_timeout=30.0) as pool:
        async with pool.checkout() as session:
            await session.feed_run('x = 20')
            with pytest.warns(DeprecationWarning) as record:
                assert session.session_id == snapshot(b'sess-1')  # pyright: ignore[reportDeprecated]
    assert str(record[0].message) == snapshot('session_id is deprecated, use `await session.get_session_id()`')


async def test_auto_resume_disabled_raises_shutdown_naming_the_session(storing_url: str):
    async with AsyncMontyRemote(storing_url, request_timeout=30.0, auto_resume=False) as pool:
        async with pool.checkout() as session:
            await session.feed_run('x = 20')
            with pytest.raises(MontyShutdown) as exc_info:
                await session.feed_run('x + 1')
            assert exc_info.value.dump == snapshot(b'sess-1')
        async with pool.checkout() as session:
            await session.load_session(b'sess-1')
            assert await session.get_session_id() == snapshot(b'sess-2')
            assert await session.feed_run('x + 1') == snapshot(21)


async def test_module_stubs_over_grpc(relay_url: str):
    def add(a: int, b: int) -> int:
        return a + b

    modules = {'tools': ExternalModule({'add': add}, stubs='def add(a: int, b: int) -> int: ...\n')}
    async with AsyncMontyRemote(relay_url) as pool:
        async with pool.checkout(type_check=True, external_modules=modules) as session:
            assert await session.feed_run('import tools\ntools.add(1, 2)') == snapshot(3)


@pytest.mark.parametrize(
    'code,error',
    [
        # under the smallest message limit, so decoding hits the budget
        ('[0] * 1_000', 'frame exceeds decode memory budget'),
        # over the message limit, so the frame is refused before it is buffered
        ('[0] * 100_000', r'frame of \d+ bytes exceeds maximum of 65536 bytes'),
    ],
)
async def test_host_decode_budget_rejects_large_results(relay_url: str, code: str, error: str):
    async with AsyncMontyRemote(relay_url, max_decode_bytes=4096) as pool:
        async with pool.checkout() as session:
            assert await session.feed_run('6 * 7') == snapshot(42)
            with pytest.raises(RuntimeError, match=error):
                await session.feed_run(code)
        async with pool.checkout() as session:
            assert await session.feed_run('6 * 7') == snapshot(42)


def test_decode_budget_preserves_timeout_validation():
    with pytest.raises(ValueError, match='invalid request_timeout:'):
        AsyncMontyRemote('http://127.0.0.1:1', max_decode_bytes=4096, request_timeout=-1.0)


@pytest.mark.parametrize('max_decode_bytes', [None, 0, 1, (1 << 30) - 1, 1 << 30])
def test_decode_budget_accepts_values_within_ceiling(max_decode_bytes: int | None):
    AsyncMontyRemote('http://127.0.0.1:1', max_decode_bytes=max_decode_bytes)


@pytest.mark.parametrize('max_decode_bytes', [(1 << 30) + 1, sys.maxsize])
def test_decode_budget_rejects_values_above_ceiling(max_decode_bytes: int):
    with pytest.raises(ValueError, match=r'^max_decode_bytes must be at most 1073741824 bytes \(1 GiB\)$'):
        AsyncMontyRemote('http://127.0.0.1:1', max_decode_bytes=max_decode_bytes)


@pytest.mark.parametrize('max_decode_bytes', [-1, 1 << 128])
def test_decode_budget_rejects_values_outside_usize(max_decode_bytes: int):
    with pytest.raises(OverflowError):
        AsyncMontyRemote('http://127.0.0.1:1', max_decode_bytes=max_decode_bytes)


@asynccontextmanager
async def _serve_behaviour(behaviour: Any) -> AsyncGenerator[str]:
    """Serves `behaviour` as the session RPC for the block, yielding the URL to dial."""
    relay = _load_relay_script()
    server, url = await relay.start_server(relay.SessionHandler(behaviour), '127.0.0.1', 0)
    try:
        yield url
    finally:
        await server.stop(None)


@pytest.mark.parametrize('bundled', [True, False], ids=['first-feed', 'later-feed'])
@pytest.mark.parametrize('cause', [None, 0, 1, 73], ids=['missing', 'unspecified', 'relay-deadline', 'future'])
async def test_terminal_error_reply_before_trailers(bundled: bool, cause: int | None):
    opens = 0
    # Complete with one result node, integer 7.
    complete_seven = b'\x32\x08\x12\x06\x08\x01\x12\x02\x28\x0e'
    reason = b'the request exceeded the server time limit for a single turn'

    async def behaviour(
        requests: AsyncIterator[bytes], context: aio.ServicerContext[bytes, bytes]
    ) -> AsyncIterator[bytes]:
        nonlocal opens
        opens += 1
        await context.send_initial_metadata(())
        await anext(requests)  # Configure carrying the first feed.
        if not bundled:
            yield complete_seven
            await anext(requests)
        raised = _bytes_field(1, b'TimeoutError') + _bytes_field(2, reason)
        error = _bytes_field(1, raised)
        if cause is not None:
            error += b'\x10' + _encode_varint(cause)
        yield _bytes_field(7, error)
        # Hold trailers until the next request or EOF. A known terminal
        # reply must end the checkout without waiting for either.
        if await anext(requests, None) is not None:
            yield complete_seven

    async with _serve_behaviour(behaviour) as url, AsyncMontyRemote(url) as pool, pool.checkout() as session:
        if not bundled:
            assert await session.feed_run('7') == snapshot(7)
        if cause == 1:
            with anyio.fail_after(2), pytest.raises(MontyDisconnectError) as caught:
                await session.feed_run('slow()')
            assert caught.value.cause == snapshot('turn_timeout')
            assert caught.value.status_code is None
            assert caught.value.status_message is None
            assert caught.value.transport_error is None
            with pytest.raises(RuntimeError, match='this checkout has already been finished'):
                await session.feed_run('7')
        else:
            with anyio.fail_after(2), pytest.raises(MontyRuntimeError) as caught:
                await session.feed_run('slow()')
            assert isinstance(caught.value.exception(), TimeoutError)
            assert str(caught.value.exception()) == snapshot(
                'the request exceeded the server time limit for a single turn'
            )
            assert await session.feed_run('7') == snapshot(7)
    assert opens == snapshot(1)


async def test_terminal_error_reply_still_requires_exception():
    async def behaviour(
        requests: AsyncIterator[bytes], context: aio.ServicerContext[bytes, bytes]
    ) -> AsyncIterator[bytes]:
        await context.send_initial_metadata(())
        await anext(requests)
        yield _bytes_field(7, b'\x10\x01')

    async with _serve_behaviour(behaviour) as url, AsyncMontyRemote(url) as pool, pool.checkout() as session:
        with pytest.raises(RuntimeError, match='error event with no exception'):
            await session.feed_run('slow()')


@pytest.mark.parametrize(
    'status,message,trailer,cause',
    [
        (grpc.StatusCode.RESOURCE_EXHAUSTED, 'session capacity exhausted', 'capacity', 'capacity'),
        (grpc.StatusCode.DEADLINE_EXCEEDED, '再起動中 🐍', 'idle_timeout', 'idle_timeout'),
        (grpc.StatusCode.DEADLINE_EXCEEDED, 'relay turn deadline', 'turn_timeout', 'turn_timeout'),
        (
            grpc.StatusCode.DEADLINE_EXCEEDED,
            'worker watchdog deadline expired; session ended',
            'worker_watchdog',
            'worker_watchdog',
        ),
        (grpc.StatusCode.DEADLINE_EXCEEDED, 'new limit', 'future_timeout', None),
        (grpc.StatusCode.INTERNAL, 'relay fell over', None, None),
        (None, None, None, None),
    ],
)
async def test_disconnect_details(
    status: grpc.StatusCode | None, message: str | None, trailer: str | None, cause: str | None
):
    """A server's status, with or without a cause, and a plain stream end keep
    distinct diagnostics through the public API."""

    async def behaviour(
        requests: AsyncIterator[bytes], context: aio.ServicerContext[bytes, bytes]
    ) -> AsyncIterator[bytes]:
        await context.send_initial_metadata(())
        await anext(requests)  # Configure, carrying the first feed
        if status is not None:
            assert message is not None
            trailers = () if trailer is None else (('monty-cause', trailer),)
            await context.abort(status, message, trailing_metadata=trailers)
        return
        yield b''

    async with _serve_behaviour(behaviour) as url:
        async with AsyncMontyRemote(url, auto_resume=False) as pool:
            async with pool.checkout() as session:
                with pytest.raises(MontyDisconnectError) as caught:
                    await session.feed_run('1 + 1')
                err = caught.value
                assert err.status_code == ('OK' if status is None else status.name)
                assert err.status_message == message
                assert err.cause == cause
                assert err.transport_error is None
                reason = 'OK' if status is None else f'{status.name}{f" ({cause})" if cause else ""}: {message}'
                assert str(err) == f'monty worker connection closed while waiting for a reply: {reason}'
                with pytest.raises(AttributeError):
                    setattr(err, 'status_code', 'OK')


async def test_refused_stream_fails_the_checkout():
    """A server refusing the stream before admitting it — at capacity, say —
    fails the checkout with its status, never with a worker that then fails."""

    async def behaviour(
        _requests: AsyncIterator[bytes], context: aio.ServicerContext[bytes, bytes]
    ) -> AsyncIterator[bytes]:
        await context.abort(
            grpc.StatusCode.RESOURCE_EXHAUSTED, 'server at capacity', trailing_metadata=(('monty-cause', 'capacity'),)
        )
        yield b''  # pragma: no cover - makes this an async generator

    async with _serve_behaviour(behaviour) as url:
        async with AsyncMontyRemote(url) as pool:
            with pytest.raises(MontyRefusedError) as exc_info:
                async with pool.checkout():
                    pass
    assert str(exc_info.value) == snapshot(
        f'{url} refused the session: RESOURCE_EXHAUSTED (capacity): server at capacity'
    )
    assert exc_info.value.status_code == snapshot('RESOURCE_EXHAUSTED')
    assert exc_info.value.status_message == snapshot('server at capacity')
    assert exc_info.value.cause == snapshot('capacity')
    assert repr(exc_info.value) == snapshot(
        f'MontyRefusedError({url} refused the session: RESOURCE_EXHAUSTED (capacity): server at capacity)'
    )


async def test_checkout_retries_once_with_only_retry_after():
    attempts = 0
    metadata_calls = 0
    seen_headers: list[str] = []

    def metadata():
        nonlocal metadata_calls
        metadata_calls += 1
        return {'x-checkout-id': f'checkout-{metadata_calls}'}

    async def behaviour(
        _requests: AsyncIterator[bytes], context: aio.ServicerContext[bytes, bytes]
    ) -> AsyncIterator[bytes]:
        nonlocal attempts
        attempts += 1
        checkout_id = dict(context.invocation_metadata() or ())['x-checkout-id']
        assert isinstance(checkout_id, str)
        seen_headers.append(checkout_id)
        await context.abort(
            grpc.StatusCode.UNAVAILABLE,
            f'worker full on attempt {attempts}',
            trailing_metadata=(('retry-after', '0'),),
        )
        yield b''

    async with _serve_behaviour(behaviour) as url, AsyncMontyRemote(url, metadata=metadata) as pool:
        with pytest.raises(MontyRefusedError) as caught:
            async with pool.checkout():
                pass
    assert metadata_calls == 1
    assert seen_headers == ['checkout-1', 'checkout-1']
    assert attempts == snapshot(2)
    assert caught.value.status_message == snapshot('worker full on attempt 2')
    assert caught.value.retry_after == snapshot(0.0)


@pytest.mark.parametrize(
    'hints,expected_delay', [((), None), (('invalid',), None), (('3',), 3.0), (('0', '3'), None), (('0', '0'), None)]
)
async def test_checkout_requires_one_valid_short_hint(hints: tuple[str, ...], expected_delay: float | None):
    attempts = 0

    async def behaviour(
        _requests: AsyncIterator[bytes], context: aio.ServicerContext[bytes, bytes]
    ) -> AsyncIterator[bytes]:
        nonlocal attempts
        attempts += 1
        await context.abort(
            grpc.StatusCode.UNAVAILABLE,
            'worker capacity',
            trailing_metadata=tuple(('retry-after', hint) for hint in hints),
        )
        yield b''

    async with _serve_behaviour(behaviour) as url, AsyncMontyRemote(url, request_timeout=10) as pool:
        with pytest.raises(MontyRefusedError) as caught:
            async with asyncio.timeout(2), pool.checkout():
                pass
    assert attempts == 1
    assert caught.value.retry_after == expected_delay


@pytest.mark.parametrize('checkout_timeout,request_timeout', [(1, 10), (10, 1), (None, 10)])
async def test_checkout_retry_timeout_returns_the_original_refusal(checkout_timeout: int | None, request_timeout: int):
    attempts = 0

    async def behaviour(
        _requests: AsyncIterator[bytes], context: aio.ServicerContext[bytes, bytes]
    ) -> AsyncIterator[bytes]:
        nonlocal attempts
        attempts += 1
        if attempts == 1:
            await context.abort(
                grpc.StatusCode.UNAVAILABLE,
                'try again later',
                trailing_metadata=(('retry-after', '0'),),
            )
        await asyncio.Event().wait()  # the retry never receives response headers
        yield b''

    async with (
        _serve_behaviour(behaviour) as url,
        AsyncMontyRemote(url, checkout_timeout=checkout_timeout, request_timeout=request_timeout) as pool,
    ):
        with pytest.raises(MontyRefusedError) as caught:
            async with asyncio.timeout(8), pool.checkout():
                pass
    assert attempts == 2
    assert caught.value.status_message == 'try again later'
    assert caught.value.retry_after == 0


async def test_cancelling_checkout_during_backoff_frees_the_only_pool_slot():
    attempts = 0
    refused = asyncio.Event()

    async def behaviour(
        requests: AsyncIterator[bytes], context: aio.ServicerContext[bytes, bytes]
    ) -> AsyncIterator[bytes]:
        nonlocal attempts
        attempts += 1
        if attempts == 1:
            try:
                await context.abort(
                    grpc.StatusCode.UNAVAILABLE,
                    'try again later',
                    trailing_metadata=(('retry-after', '1'),),
                )
            finally:
                refused.set()
        await context.send_initial_metadata(())
        async for _frame in requests:
            pass
        yield b''  # keeps this an async generator

    async def checkout(pool: AsyncMontyRemote):
        async with pool.checkout():
            pass

    async with _serve_behaviour(behaviour) as url, AsyncMontyRemote(url, max_processes=1) as pool:
        task = asyncio.create_task(checkout(pool))
        try:
            await asyncio.wait_for(refused.wait(), timeout=3)
            with pytest.raises(TimeoutError):
                await asyncio.wait_for(checkout(pool), timeout=0.1)
        finally:
            task.cancel()
            with pytest.raises(asyncio.CancelledError):
                await task
        await asyncio.wait_for(checkout(pool), timeout=3)
        assert attempts == 2


async def test_admitted_feed_with_retryable_status_is_never_replayed():
    attempts = 0
    input_frames = 0

    async def behaviour(
        requests: AsyncIterator[bytes], context: aio.ServicerContext[bytes, bytes]
    ) -> AsyncIterator[bytes]:
        nonlocal attempts, input_frames
        attempts += 1
        await context.send_initial_metadata(())
        await anext(requests)  # Configure carries the first feed.
        input_frames += 1
        await context.abort(
            grpc.StatusCode.UNAVAILABLE,
            'capacity changed',
            trailing_metadata=(('retry-after', '0'),),
        )
        yield b''

    async with _serve_behaviour(behaviour) as url, AsyncMontyRemote(url) as pool:
        async with pool.checkout() as session:
            with pytest.raises(MontyDisconnectError) as caught:
                await session.feed_run('21 * 2')
    assert caught.value.status_code == 'UNAVAILABLE'
    assert attempts == input_frames == 1


@pytest.mark.parametrize(
    'code,retryable',
    [
        (grpc.StatusCode.RESOURCE_EXHAUSTED, True),
        (grpc.StatusCode.UNAVAILABLE, True),
        (grpc.StatusCode.UNAUTHENTICATED, False),
        (grpc.StatusCode.PERMISSION_DENIED, False),
    ],
)
@pytest.mark.parametrize('header,delay', [('12', 12.0), ('invalid', None), (None, None)])
async def test_refusal_retry_details(code: grpc.StatusCode, retryable: bool, header: str | None, delay: float | None):
    async def behaviour(
        requests: AsyncIterator[bytes], context: aio.ServicerContext[bytes, bytes]
    ) -> AsyncIterator[bytes]:
        trailers = () if header is None else (('retry-after', header),)
        await context.abort(code, 'session unavailable', trailing_metadata=trailers)
        yield b''

    async with _serve_behaviour(behaviour) as url, AsyncMontyRemote(url) as pool:
        with pytest.raises(MontyRefusedError) as caught:
            async with pool.checkout():
                pass
    assert caught.value.retryable == retryable
    assert caught.value.retry_after == delay
    assert caught.value.status_code == code.name


async def test_unexpected_server_status_is_a_connect_error():
    attempts = 0

    async def behaviour(
        requests: AsyncIterator[bytes], context: aio.ServicerContext[bytes, bytes]
    ) -> AsyncIterator[bytes]:
        nonlocal attempts
        attempts += 1
        await context.abort(
            grpc.StatusCode.UNIMPLEMENTED,
            'unknown service',
            trailing_metadata=(('monty-cause', 'protocol_violation'), ('retry-after', '0')),
        )
        yield b''

    async with _serve_behaviour(behaviour) as url, AsyncMontyRemote(url) as pool:
        with pytest.raises(MontyConnectError) as caught:
            async with pool.checkout():
                pass
    assert attempts == 1
    assert caught.value.status_code == snapshot('UNIMPLEMENTED')
    assert caught.value.status_message == snapshot('unknown service')
    assert caught.value.cause == snapshot('protocol_violation')
    assert caught.value.transport_error == snapshot(None)
    assert str(caught.value) == f'{url}: UNIMPLEMENTED (protocol_violation): unknown service'
    assert repr(caught.value) == f'MontyConnectError({url}: UNIMPLEMENTED (protocol_violation): unknown service)'


async def test_cpu_server_requires_a_finite_request_timeout():
    extra_requests: list[bytes] = []

    async def behaviour(
        requests: AsyncIterator[bytes], context: aio.ServicerContext[bytes, bytes]
    ) -> AsyncIterator[bytes]:
        await context.send_initial_metadata(())
        await anext(requests)
        yield _bytes_field(_EVENT_OK, b'') + b'\xf0\x01\x01'
        async for request in requests:
            extra_requests.append(request)

    async with _serve_behaviour(behaviour) as url, AsyncMontyRemote(url, request_timeout=None) as pool:
        async with pool.checkout() as session:
            with pytest.raises(MontyConfigurationError) as caught:
                await session.feed_run('1 + 1')
    assert str(caught.value) == snapshot('CPU execution clock requires a finite client request_timeout')
    assert repr(caught.value) == snapshot(
        'MontyConfigurationError(CPU execution clock requires a finite client request_timeout)'
    )
    assert extra_requests == snapshot([])


async def test_child_that_cannot_start_refuses_the_checkout(tmp_path: Path):
    """A relay whose child cannot start refuses the stream before admitting it,
    so the checkout fails with the status rather than a session that then fails."""
    relay = _load_relay_script()
    server, url = await relay.start_relay(str(tmp_path / 'no-such-monty'), '127.0.0.1', 0)
    try:
        async with AsyncMontyRemote(url) as pool:
            with pytest.raises(MontyRefusedError) as exc_info:
                async with pool.checkout():
                    pass
        assert str(exc_info.value).startswith(
            f'{url} refused the session: UNAVAILABLE: cannot start the monty subprocess: '
        )
        assert exc_info.value.status_code == snapshot('UNAVAILABLE')
        assert exc_info.value.cause is None
    finally:
        await server.stop(None)


@pytest.mark.skipif(sys.platform == 'win32', reason='the stand-in child is a shebang script')
async def test_child_exiting_with_a_status_ends_the_stream_with_internal(tmp_path: Path):
    """A child that dies ends the stream with `INTERNAL` naming its exit status,
    distinct from a session the server simply finished."""
    script = tmp_path / 'monty'
    script.write_text(f'#!{sys.executable}\nimport sys\nsys.exit(3)\n')
    script.chmod(0o755)
    relay = _load_relay_script()
    server, url = await relay.start_relay(str(script), '127.0.0.1', 0)
    try:
        async with AsyncMontyRemote(url, auto_resume=False) as pool:
            # the session's first request carries its configuration out, so
            # that is where the child's death surfaces
            async with pool.checkout() as session:
                with pytest.raises(MontyDisconnectError) as caught:
                    await session.feed_run('1 + 1')
        assert caught.value.status_code == 'INTERNAL'
        assert caught.value.status_message == 'monty subprocess exited with status 3'
    finally:
        await server.stop(None)


async def test_a_failed_admission_reaps_the_child():
    """An admission that fails or is cancelled before the bridge starts does
    not leave the child it spawned running."""
    relay = _load_relay_script()

    class RefusingContext:
        async def send_initial_metadata(self, metadata: Any) -> None:
            raise RuntimeError('the stream went away before admission')

    async def no_requests() -> AsyncIterator[bytes]:
        return
        yield b''

    async with _reaping_children(relay) as spawned:
        stream = relay.relay_behaviour(find_monty_binary())(no_requests(), RefusingContext())
        with pytest.raises(RuntimeError, match='before admission'):
            await stream.__anext__()
        # checked before the helper's own reap on exit
        assert len(spawned) == 1
        assert spawned[0].returncode is not None


async def test_a_broken_child_pipe_ends_the_bridge():
    """A read error on the child's pipe, not just its EOF, ends the bridge with
    the child's exit status rather than waiting forever."""
    relay = _load_relay_script()

    class Stdin:
        def write(self, data: bytes) -> None:
            pass

        async def drain(self) -> None:
            pass

        def close(self) -> None:
            pass

    class Stdout:
        async def readexactly(self, n: int) -> bytes:
            raise OSError('pipe broke')

    class Child:
        stdin = Stdin()
        stdout = Stdout()
        returncode: int | None = None

        def kill(self) -> None:
            self.returncode = 9

        async def wait(self) -> int:
            if self.returncode is None:
                self.returncode = 1
            return self.returncode

    async def no_requests() -> AsyncIterator[bytes]:
        return
        yield b''

    async def consume() -> None:
        async for _ in relay.bridge_stream(no_requests(), Child()):
            pass

    with pytest.raises(relay.ChildExited) as caught:
        await asyncio.wait_for(consume(), 5)
    assert caught.value.status == 1


async def test_out_of_memory_status_raises_memory_error():
    """A server reporting the worker ran out of memory ends the session with the
    same `MemoryError` a local out-of-memory kill raises."""

    async def behaviour(
        requests: AsyncIterator[bytes], context: aio.ServicerContext[bytes, bytes]
    ) -> AsyncIterator[bytes]:
        await context.send_initial_metadata(())
        await anext(requests)  # Configure, carrying the first feed
        await context.abort(
            grpc.StatusCode.RESOURCE_EXHAUSTED,
            'worker exceeded its memory limit',
            trailing_metadata=(('monty-cause', 'out_of_memory'),),
        )
        yield b''

    async with _serve_behaviour(behaviour) as url:
        async with AsyncMontyRemote(url) as pool:
            async with pool.checkout() as session:
                with pytest.raises(MontyRuntimeError) as exc_info:
                    await session.feed_run("x = 'a' * 10**9")
    assert exc_info.value.display(format='msg') == snapshot('the worker exceeded its memory limit and was terminated')


@asynccontextmanager
async def _serve_recording() -> AsyncGenerator[tuple[str, list[dict[str, str]], list[int]]]:
    """Serves the relay's bridge, yielding its URL, the request metadata of each stream
    as it opens, and the index of each stream once it receives a request."""
    relay = _load_relay_script()
    bridge = relay.relay_behaviour(find_monty_binary())
    opened: list[dict[str, str]] = []
    used: list[int] = []

    async def behaviour(
        requests: AsyncIterator[bytes], context: aio.ServicerContext[bytes, bytes]
    ) -> AsyncIterator[bytes]:
        index = len(opened)
        opened.append({key: value for key, value in context.invocation_metadata() or () if isinstance(value, str)})

        async def recording() -> AsyncIterator[bytes]:
            async for request in requests:
                if index not in used:
                    used.append(index)
                yield request

        async with aclosing(bridge(recording(), context)) as events:
            async for event in events:
                yield event

    async with _reaping_children(relay), _serve_behaviour(behaviour) as url:
        yield url, opened, used


async def _wait_for(condition: Callable[[], bool]) -> None:
    """Polls `condition` for up to five seconds."""
    for _ in range(500):
        if condition():
            return
        await asyncio.sleep(0.01)
    raise AssertionError('condition not met within 5s')


async def test_pre_warm_opens_sessions_before_checkout():
    """`__aenter__` opens the pre-warmed sessions; a checkout takes one, and it is replaced."""
    async with _serve_recording() as (url, opened, used):
        async with AsyncMontyRemote(url, request_timeout=30.0, pre_warm=2, max_processes=4) as pool:
            await _wait_for(lambda: len(opened) == 2)
            assert used == snapshot([])
            async with pool.checkout() as session:
                assert await session.feed_run('1 + 1') == snapshot(2)
            await _wait_for(lambda: len(opened) == 3)
            assert len(used) == snapshot(1)
            assert used[0] in (0, 1)


async def test_a_checkout_waits_for_a_pre_warmed_session_still_opening():
    """Without `pre_warm_wait`, a checkout straight after `__aenter__` takes the session
    already opening, rather than opening another."""
    async with _serve_recording() as (url, opened, used):
        async with AsyncMontyRemote(url, request_timeout=30.0, pre_warm=1, pre_warm_wait=False) as pool:
            async with pool.checkout() as session:
                assert await session.feed_run('1 + 1') == snapshot(2)
            await _wait_for(lambda: len(opened) == 2)
            assert used == snapshot([0])


async def test_pre_warm_calls_metadata_for_each_ready_session():
    """The pool calls `metadata` for each session it pre-warms, and a checkout whose own
    call returned the same value takes one."""
    calls = 0

    def provide_metadata() -> dict[str, str]:
        nonlocal calls
        calls += 1
        return {'authorization': 'Bearer one'}

    async with _serve_recording() as (url, opened, used):
        async with AsyncMontyRemote(url, request_timeout=30.0, pre_warm=1, metadata=provide_metadata) as pool:
            async with pool.checkout() as session:
                assert await session.feed_run('1 + 1') == snapshot(2)
            await _wait_for(lambda: len(opened) == 2)
            assert used == snapshot([0])
    assert [metadata['authorization'] for metadata in opened] == snapshot(['Bearer one', 'Bearer one'])
    # the two ready sessions, and the checkout's own call
    assert calls == snapshot(3)


async def test_pre_warm_session_is_not_taken_with_other_metadata():
    """A checkout never runs on a session opened with other metadata: a changed value
    closes the ready session unused, and the checkout opens its own."""
    token = 'Bearer one'

    async with _serve_recording() as (url, opened, used):
        async with AsyncMontyRemote(
            url, request_timeout=30.0, pre_warm=1, metadata=lambda: {'authorization': token}
        ) as pool:
            await _wait_for(lambda: len(opened) == 1)
            token = 'Bearer two'
            async with pool.checkout() as session:
                assert await session.feed_run('1 + 1') == snapshot(2)
            await _wait_for(lambda: len(opened) == 3)
            assert [opened[index]['authorization'] for index in used] == snapshot(['Bearer two'])
    assert [metadata['authorization'] for metadata in opened] == snapshot(['Bearer one', 'Bearer two', 'Bearer two'])


async def test_pre_warm_wait_raises_from_aenter_when_the_server_refuses():
    async def behaviour(
        _requests: AsyncIterator[bytes], context: aio.ServicerContext[bytes, bytes]
    ) -> AsyncIterator[bytes]:
        await context.abort(grpc.StatusCode.RESOURCE_EXHAUSTED, 'server at capacity')
        yield b''  # pragma: no cover - makes this an async generator

    async with _serve_behaviour(behaviour) as url:
        with pytest.raises(MontyRefusedError) as exc_info:
            async with AsyncMontyRemote(url, pre_warm=1):
                pass
    assert str(exc_info.value).removeprefix(url) == snapshot(
        ' refused the session: RESOURCE_EXHAUSTED: server at capacity'
    )


async def test_pre_warm_metadata_failure_raises_from_aenter():
    with pytest.raises(MontyConfigurationError) as exc_info:
        async with AsyncMontyRemote('http://127.0.0.1:1', pre_warm=1, metadata=raise_no_token):
            pass
    assert str(exc_info.value) == snapshot('metadata callback failed: ValueError: no token available')


async def test_pre_warm_above_max_processes_is_refused():
    with pytest.raises(MontyConfigurationError) as exc_info:
        async with AsyncMontyRemote('http://127.0.0.1:1', pre_warm=3, max_processes=2):
            pass
    assert str(exc_info.value) == snapshot('invalid pool size: pre_warm=3 max_processes=2')
