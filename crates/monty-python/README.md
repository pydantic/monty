# pydantic-monty-client

Python client for the Monty sandbox.
Requires Python 3.11 or newer.

Most users want [`pydantic-monty`](https://pypi.org/project/pydantic-monty/)
instead, which pulls in this package plus
[`pydantic-monty-runtime`](https://pypi.org/project/pydantic-monty-runtime/) and
is documented in full on its PyPI page.

Install this package directly to use the remote client alone,
or if you're installing the `monty` binary another way.

```bash
uv add pydantic-monty-client
# or
pip install pydantic-monty-client
```

The client wheel does not contain the worker, vendored CPython modules, or typeshed stubs.
The client source distribution contains the `monty` and `monty-typeshed` crates with their upstream licences and notices,
but not `monty-runtime`.

## Usage with a remote monty server

You can use this library alone to connect to a remote monty server over gRPC: one HTTP/2 connection per pool, one
stream per session. `AsyncMontyWebsocket` is the same class under its former name, deprecated.

```python test="skip"
from pydantic_monty import AsyncMontyRemote


async def main() -> None:
    url = 'http://...'
    async with AsyncMontyRemote(url) as pool:
        async with pool.checkout() as session:
            output = await session.feed_run('1 + 1')
            print('output ->', output)


if __name__ == '__main__':
    import asyncio

    asyncio.run(main())
```

`AsyncMontyRemote(url, pre_warm=2)` keeps two sessions open and ready, so a checkout takes one, or waits for one still
dialing, instead of dialing; a checkout that finds neither dials for itself.
`__aenter__` waits for them to open, raising if one cannot (`pre_warm_wait=False` opens them in the background
instead, retrying a failed open with a backoff); they are replaced in the background as checkouts take them, and count
against `max_processes`.
`metadata` is called for each of these sessions as the pool dials it, from a pool thread; a checkout takes one only if
its own `metadata` call returned the same value, and otherwise closes the ready sessions and dials for itself.
Leave `pre_warm` off when one pool's checkouts send different metadata, such as per-user credentials.

`MontyDisconnectError` exposes `status_code`, `status_message`, `cause` and `transport_error` when available.
These fields preserve the status the server ended the stream with, or the transport or protocol failure, not proof that
the request did or did not run.
The client does not automatically replay a disconnected request.
Disconnect messages include the server's status, cause and message, or the transport error.
`MontyRefusedError`, with `status_code`, `status_message` and `cause`, is a server refusing to open the session at all;
nothing ran.
It subclasses `MontyError`, not `RuntimeError`, so a retry loop around `checkout()` must catch it by name.
Its `retryable` attribute identifies temporary refusals, and `retry_after` gives the server's suggested delay in seconds, when present.
The client retries a refused checkout once when the server sends a single valid `Retry-After` of at most two seconds.
The wait and retry share a five-second budget and respect the original checkout and dial deadlines.
Remote connection failures raise `MontyConnectError`, a `MontyError` subclass with `status_code`,
`status_message`, `cause` and `transport_error` attributes.
A CPU-mode remote server requires a finite client `request_timeout`; without one, checkout raises `MontyConfigurationError`.
Malformed request metadata also raises `MontyConfigurationError` before any connection attempt.
Creating a pool with invalid settings raises it too: `min_processes` (or `pre_warm`) above `max_processes`, or a local CPU clock
off Linux or without a finite `request_timeout`.

Operations under `AsyncMonty` or `AsyncMontyRemote` return coroutines, not eagerly started `asyncio.Future` objects.
Await them directly or schedule them with `asyncio.create_task()` if you need a task to cancel.
Blocking callbacks block the event loop; see [async host functions](https://pydantic.dev/docs/monty/concepts/host-functions/#async-host-functions).

By default a session of any pool, local or remote, starts with an [import prelude](https://pydantic.dev/docs/monty/limitations/modules/#import-prelude):
modules such as `json` are bound by `lazy import` and load on first use of their name.
`inputs` and assignments rebind those names; while a prelude binding stands, `external_lookup` is not asked for that name.
Pass `checkout(import_prelude=False)` to require explicit imports.
A worker or remote server older than the option ignores it, so its sessions require explicit imports.

## Host decode budget

`AsyncMontyRemote(max_decode_bytes=...)` can lower the default 1 GiB allocation budget for each decoded protocol frame.
Values above 1 GiB are rejected when the client is constructed.
The budget excludes wire buffers and Python conversion, and does not change
sandbox memory limits. Exhaustion ends the session with a protocol error;
the client does not replay the request.
Separately, the transport refuses any message larger than the budget, clamped between 64 KiB and the 256 MiB frame limit, before buffering it.

## Usage with a local monty worker

Use one `with` or `async with` block at a time per session.
Each entry gets a separate checkout, host object store and module cache.
Snapshots from an earlier block cannot invoke callbacks, resume or abort the new feed.

Call `snapshot.abort()` or `await snapshot.abort()` to end a suspended feed and keep the session available for another feed.
This consumes the snapshot and preserves changes made before the suspension.
The type checker omits the aborted snippet from later checks.
Aborting skips sandbox exception handlers and cleanup blocks.
Host calls already in progress may still finish.
Awaiting an unresolved host future from the aborted feed raises `RuntimeError` in a later feed.

Async resume and abort operations claim the snapshot when the coroutine starts running.
Cancelling an abort while it waits for the session releases its claim.
`snapshot.dump()` raises `RuntimeError` if the session is busy.

`AsyncFutureSnapshot.resume_auto()` raises without consuming the snapshot when no host coroutines remain to await,
including after `load_snapshot()`.
Resolve the pending calls manually with `await snapshot.resume({call_id: {'return_value': value}})` instead.

Host objects and classes cross the boundary through the `ClassInstance` / `ClassType` wrappers; see the
`pydantic-monty` README.
`external_modules` on `checkout()` maps import names to entries for every feed of the session, each either an
`ExternalModule` or a zero-argument factory returning one; the mapping is read live and each entry validated at its
first import, and a factory runs once, when a feed first needs it, and may be async under `AsyncMonty`.
An `ExternalModule` copies its `attrs` dict at construction and imports as a `module` object: callables become host
functions, nested `ExternalModule` values become importable submodules, and other values are converted normally.
Its `id` identifies the module when it crosses back out of the sandbox.
With `pool.checkout(type_check=True)`, `feed_run(..., mount=...)` also [checks static file imports](https://pydantic.dev/docs/monty/type-checking/#imports-from-mounted-files), preferring neighbouring `.pyi` files.
With `stream_async_calls` (on by default for `AsyncMontyRemote`, off for `AsyncMonty`), a `feed_run` call to a
coroutine function (by `inspect.iscoroutinefunction`) in `external_lookup`
or an `ExternalModule` that is not awaited at once starts without suspending the worker: the call returns an awaitable
at once, and the host's result or error arrives at the `await`.
`feed_start()` and the sync `Monty` suspend at every call.
The optional `.pyi` source in `stubs` is requested at the first type-checked import and retained for the session.
An import of a non-bundled name the mapping does not answer reads `<cwd>/name/__init__.py` (or `name.py`) through the
`os` handler, then the feed's mounts, and runs it as the module, once per session.

This requires the `pydantic-monty-runtime` package, which is generally
installed as part of the `pydantic-monty` meta-package.

`Monty(pre_warm=2)` and `AsyncMonty(pre_warm=2)` keep two idle workers ready beyond those checked out: each one a
checkout takes is replaced in the background, and a checkout that finds none waits for one already spawning, or spawns
its own when every spawning one is already claimed.
They count against `max_processes`, alongside `min_processes`, which stays a floor on live workers, so a `pre_warm`
above `max_processes` raises `MontyConfigurationError`.

```python
from pydantic_monty import Monty

with Monty() as pool:
    with pool.checkout(limits={'max_suspensions': 100}) as session:
        print(session.feed_run('1 + 2'))
        #> 3
```

`max_suspensions` limits host-serviced suspensions per checkout (default
1000; it cannot be disabled). Exceeding it
aborts the feed with an uncatchable `RuntimeError`; the session remains usable,
but its suspension count remains spent.

or in async code:

```python
from pydantic_monty import AsyncMonty


async def main() -> None:
    async with AsyncMonty() as pool:
        async with pool.checkout() as session:
            output = await session.feed_run('1 + 1')
            print('output from local worker ->', output)
            #> output from local worker -> 2


if __name__ == '__main__':
    import asyncio

    asyncio.run(main())
```

## Where a snapshot stopped

Every snapshot exposes `position`, a `SourceRange` with `filename`, `start` and `end` locating the suspending
expression: the call of a `FunctionSnapshot`, the name of a `NameLookupSnapshot`, and the `await` the main task is
blocked on for a `FutureSnapshot`.
`start` and `end` are UTF-8 byte offsets into the source, `end` exclusive, so slice the encoded source rather than the
string; `filename` is the traceback filename of the source (`<python-input-N>` for the session's N-th feed, `<string>`
inside `eval()` / `exec()`).

```python
from pydantic_monty import FunctionSnapshot, Monty

with Monty() as pool:
    with pool.checkout() as session:
        code = 'x = 1\ny = greet(x)'
        snapshot = session.feed_start(code)
        assert isinstance(snapshot, FunctionSnapshot)
        position = snapshot.position
        print(position.start, position.end)
        #> 10 18
        print(code.encode()[position.start : position.end].decode())
        #> greet(x)
```

## Trace context for remote sessions

Each `feed_run`, `feed_start` and load on an `AsyncMontyRemote` session sends the W3C `traceparent` of the current
OpenTelemetry span, so a server that records the session parents that feed's spans to it.
When the server names its span for a call, the host callback runs with that span current, or with
`instrument_telemetry()` under Monty's own span for the call, a child of the server's.
If the server's spans are not exported to your tracing backend, spans started in host callbacks appear there without
their parent.
This needs `opentelemetry-api` only, not `instrument_telemetry()`; without the package, or without a current span,
nothing is sent.

## Tracing snapshot handlers

All sync and async snapshot types provide `snapshot.trace_context()` for manual handlers.
It returns a standard OpenTelemetry `Context`, not a context manager, and requires `opentelemetry-api` to be installed.
Use OTel's `attach` / `detach` to activate it, including across `await` in the same task:

```python
from opentelemetry import context

from pydantic_monty import FunctionSnapshot, Monty, MontyComplete

with Monty() as pool:
    with pool.checkout() as session:
        snapshot = session.feed_start('greet(name)', inputs={'name': 'Ada'})
        assert isinstance(snapshot, FunctionSnapshot)
        token = context.attach(snapshot.trace_context())
        try:
            greeting = f'hello {snapshot.args[0]}'
        finally:
            context.detach(token)
        result = snapshot.resume({'return_value': greeting})
        assert isinstance(result, MontyComplete)
        print(result.output)
        #> hello Ada
```

The returned context preserves baggage and other entries captured at `feed_start` / `load_snapshot`, with the
suspension's span when Monty tracing is enabled.
Without Monty tracing, the span is the one a remote server named for the suspension, if it named one; otherwise the
captured context is returned unchanged.
Context is not serialized: restoring captures the restoring caller's context instead.
The method does not activate the context or resume execution.
It raises `ImportError` without `opentelemetry-api`, or `RuntimeError` after resume.
Previously returned contexts remain usable but do not keep the suspension span open.
`resume_auto()` already activates the suspension span around callbacks.
See the [snapshot documentation](https://pydantic.dev/docs/monty/concepts/snapshots/).

## Restoring snapshots

`session.load_session()` and `session.load_snapshot()` require unmodified snapshots from a trusted, compatible Monty producer.
The caller must establish provenance and integrity before loading; Monty does not authenticate snapshots.
Invalid snapshots have no correctness or availability guarantees.
Successful loading does not establish validity.
See the [snapshot security documentation](https://pydantic.dev/docs/monty/concepts/security/#deserializing-snapshots).

## Working directory

Pass `cwd='/data'` to `session.feed_run()` or `session.feed_start()` to set the sandbox's virtual working directory.
The async session methods accept the same option.
The path must be absolute and uses POSIX `/` separators on every host.
On the first feed, omitting `cwd` selects the first mount's virtual path, or `/` if no mount is supplied.
The directory then persists across feeds, including successful `os.chdir(path=...)` calls, until another feed sets `cwd`.
`os.getcwd()` and `Path.cwd()` report it, and relative `open()`, `os`, and `pathlib` requests resolve against it.
Setting `cwd` does not grant filesystem access; provide `mount=` or `os=` to handle filesystem operations.

`OSAccess(max_urandom_bytes=...)` sets the largest `os.urandom()` request the default handler serves, 1 MiB by default.
Larger requests raise `MemoryError` before allocating.
`max_total_file_bytes` (50 MB) caps the `MemoryFile` content all files may grow to; a larger write raises `OSError`.
Unseeded `random` generators request host entropy only under `os_policy={'random_start': 'call_host'}`.
Otherwise they use worker OS entropy or the configured seed.

By default, `date.today()`, `datetime.now()` and the `time` module's clocks read the worker's clock.
`time.process_time()` reports `0.0` unless `os_policy={'process_time': 'elapsed'}` opts into the session's
execution time.
The pool handles `time.sleep()` and `asyncio.sleep()`, capped per call by `sleep_system_max`.
Setting `datetime` or `sleep` to `'call_host'` in `checkout(os_policy=...)` routes those calls to `os=`.
Every `time` module clock then reaches `AbstractOS.time(caller)` as the one OS function `time.time`, with `caller`
naming the function that asked (`'time.monotonic'`, `'time.localtime'`, ...).
A subclass that overrides `def time(self)` without the `caller` parameter raises `TypeError` on any clock read.
`OSAccess` answers from the host process and caps each wait at `max_sleep`.
When either cap shortens a sleep, the call returns normally without a warning.
System sleeps that exceed `max_total_sleep_secs` instead raise an uncatchable `TimeoutError`.
These caps are independent of `request_timeout`.

A `random.Random` instance or the `random.Random` class returned from the sandbox converts to its repr string.
Return the generated values or `rng.getstate()` instead.

See the [`pydantic-monty`](https://pypi.org/project/pydantic-monty/) README for
more details.

## Execution time

Execution duration limits use wall time by default.
Both clocks charge bytecode and native builtin execution, excluding host suspension.
Enable CPU mode with `Monty(execution_clock='cpu', request_timeout=2)` or the same options on `AsyncMonty`.
CPU mode needs Linux workers: on macOS or Windows, entering a CPU-mode `Monty` (`with`) or `AsyncMonty`
(`async with`) raises `MontyConfigurationError`.
Remote clients on any platform adopt the server's clock.
The clock applies to the whole pool; checkouts cannot override it.
CPU mode uses the executing thread's CPU time, sampled with a cache of up to 1 ms.
Smaller remaining budgets shorten that interval.
Execution boundaries take fresh samples. WebAssembly workers support wall time only.
Workers reject CPU configuration if the initial thread CPU counter read fails.
If the counter later becomes unusable during execution, the VM uses elapsed time for that window.
The OS controls CPU counter accuracy and resolution.
Native pool backstops use the selected clock and configured grace.
CPU mode uses an independent OS process counter and requires a finite wall-clock `request_timeout`.
Snapshots retain their clock and VM consumption.
CPU restore approximates prior supervisor usage from saved VM consumption.
The snapshot does not record protocol CPU or supervisor grace separately.
Load them through a pool with the same execution clock.
Snapshots without a clock use wall time.
