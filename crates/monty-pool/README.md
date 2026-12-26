# monty-pool

A pool of [Monty](https://github.com/pydantic/monty) worker processes for running untrusted
Python code with crash isolation.

Monty executes untrusted Python, and a Monty process can never be made fully crash-proof
against memory errors (stack overflow aborts, allocator aborts). This crate isolates those
crashes by running the interpreter **only in worker subprocesses**, reached over Monty's wire
protocol: a crashed worker kills only itself, the pool detects the death and replaces the
worker, and the parent process is never at risk.

This is the recommended way to run Monty from Rust. It is also the engine underneath the
[`pydantic-monty`](https://pypi.org/project/pydantic-monty/) Python package and the
[`@pydantic/monty`](https://www.npmjs.com/package/@pydantic/monty) JavaScript package.

## Model

A `Pool` keeps an elastic set of workers (`min_processes` prewarmed, up to `max_processes`).
Until it is closed, a subprocess pool replaces any worker that is recycled, crashes or is
discarded in the background until `min_processes` workers are live again; a replacement that
fails to spawn is retried with a doubling backoff. `pre_warm` (0 by default) is a further floor,
on ready workers and on either transport: each one a checkout takes is replaced the same
way, up to `max_processes`. It is the only floor a remote pool has, since a checked-out
session is never reused.
`Pool::checkout` dedicates one worker to one REPL session: the caller feeds snippets of code
and answers suspension events (`TurnEvent` — external function calls, OS calls, name lookups,
async futures) until the snippet completes, then `Checkout::finish` returns the worker to the
pool for reuse. A `Checkout` dropped without `finish` kills its worker instead — mid-execution
state cannot be trusted back into the pool. The session's `Configure` carries its first `feed` /
`restore` (`Configure.first`) rather than taking a turn of its own, so a worker refusing it (an
invalid `os_policy`, a clock it cannot serve) replies `SessionRefused`: that request never runs,
fails with `PoolError::Configuration`, and ends the session; a checkout that is finished without a
request never configures its worker.
`Checkout::open`, and a first `dump` or non-empty `install_dependencies`, send it alone and wait for
the reply. The first request's duration backstop also covers a freshly spawned worker's start-up:
the process is spawned before the checkout, but it may still be loading when the request goes out.

Use `Checkout::abort_feed` at any suspension to end the snippet and keep the session.
Changes made before the suspension persist at runtime.
The type checker omits the aborted snippet from later checks.
Aborting skips sandbox exception handlers and cleanup blocks.
Host work already started can still finish.
Awaiting an unresolved host future from the aborted feed raises `RuntimeError` in a later feed.

Use `Checkout::terminate` when cleanup must wait for subprocess exit.
It discards the worker and returns `Some(ExitStatus)` only after the OS confirms exit.
A remote worker or an unconfirmed subprocess exit returns `None`.
Dropping a checkout or cancelling `terminate` does not confirm physical termination.

The pool is async end-to-end and runs on [tokio](https://tokio.rs): frame reads are
cancel-safe (partial-frame state lives in the worker), and turn deadlines are ordinary timers
rather than a watchdog thread. Turn futures are not resumable after being dropped mid-flight —
the checkout notices, discards the worker, and fails the next call cleanly.

## Usage

Workers are `monty` CLI binaries spawned as subprocesses — build one with
`cargo build -p monty-runtime` in the [Monty repository](https://github.com/pydantic/monty), or
install it from PyPI as [`pydantic-monty-runtime`](https://pypi.org/project/pydantic-monty-runtime/).

```rust,no_run
use std::time::Duration;

use monty_pool::{Pool, PoolConfig, PoolError, ReplConfig, TurnEvent, on_print_sync};

#[tokio::main]
async fn main() -> Result<(), PoolError> {
    let mut config = PoolConfig::subprocess("path/to/monty");
    // no timeouts by default; set one before running untrusted code
    config.request_timeout = Some(Duration::from_secs(30));
    let pool = Pool::new(config).await?;

    let mut session = pool.checkout(&ReplConfig::default()).await?;
    let mut on_print = on_print_sync(|_stream, text| print!("{text}"));

    // session state persists between feeds on the same checkout
    session.feed("x = 21", vec![], vec![], false, &mut on_print).await?;
    let event = session.feed("x * 2", vec![], vec![], false, &mut on_print).await?;
    match event {
        TurnEvent::Complete(value) => println!("result: {value}"), // 42
        // other events are suspensions (external function calls, OS calls,
        // name lookups, futures) answered with `resume` / `resume_name_lookup`
        // / `resume_futures` to continue the turn
        other => println!("suspended: {other:?}"),
    }

    // return the worker to the pool for reuse by the next checkout
    session.finish().await?;
    Ok(())
}
```

`ReplConfig::import_prelude` defaults to true: the worker runs a prelude of `lazy import` statements when it creates
the session, so common modules such as `json` load on first use of their name. Set it to false for a new session to
require explicit imports; a restored session keeps the bindings of its dump. A worker that predates
`Configure.import_prelude` ignores it and runs no prelude.

`ReplConfig` sets per-session `ResourceLimits`, type checking of every snippet, and `print_flush_interval`.
The flush interval batches `print()` output; `Duration::ZERO` sends one event per completed line.
Its `os_policy` sets the clock, timezone, initial random state and sleep policy for the session.
`CallHost` delegates calls to the caller's OS handler through `TurnEvent::OsCall`.
Every suspension variant of `TurnEvent` carries `position`, a `SourceRange` locating the suspending expression.

With `PoolConfig::stream_async_calls` (on for `PoolConfig::remote`, off for `PoolConfig::subprocess`) and a handler
passed to `Checkout::set_streamed_call_handler`, calls to async host functions (a `MontyObject::async_function` value,
or a name given to `Checkout::set_async_functions`) that the sandbox does not await at once do not suspend: the worker
sends them mid-turn and keeps running.
Without a handler, or after `set_async_functions(None)`, they suspend like any call for the feeds that follow.
A worker that predates `Configure.accepts_streamed_calls` ignores all of this and suspends at each call as before.
The turn awaits the handler for each call as it awaits `on_print`, so calls and prints reach the host in the order the
sandbox made them; start the call there, and settle it with `resume_futures` once a `TurnEvent::ResolveFutures` names it.
Each started call counts against `max_suspensions`.
Within a feed, calls whose results the host has not sent may hold at most a quarter of `PoolConfig::max_decode_bytes`
(256 MiB by default) of arguments; past that the pool discards the worker and the session ends with a `MemoryError`.
The count restarts with each feed, so a `StreamedCall` a handler keeps past its feed is the handler's to free.
The default `SleepMode::System` sets `system_sleep` to the capped delay for the caller to await directly.
`SleepMode::Zero` returns immediately.

`Checkout::feed` accepts inputs exposed as sandbox globals and per-feed filesystem mounts (`MountSpec`); mounts that
overlap on the host or repeat a virtual path fail the feed with a session-preserving `PoolError::Runtime`.
`Checkout::feed_with_cwd` also changes the working directory, which defaults to the first feed's first mount and persists.
`Checkout::feed_with` and `Checkout::restore_with` also take `TurnOptions`, whose `traceparent` names the span the
turn was started under (see [trace context](#trace-context)).
`Checkout::worker_id` identifies a worker within its pool independently of PID reuse, for either transport.
It returns `None` after the worker is released or discarded; `Checkout::pid` remains the subprocess-only OS diagnostic.

`Checkout::dump` snapshots a session; `Checkout::restore` can restore it on another worker or machine.
The restored session uses the restoring checkout's `ReplConfig::os_policy`, not the one it was dumped under.
The caller must establish that restored bytes are unmodified output from a trusted, compatible Monty producer.
Neither the pool nor the interpreter authenticates snapshots; successful loading does not establish validity.
Invalid snapshots have no correctness or availability guarantees.

## Protections over in-process execution

- **Crash isolation** — a segfault, stack-overflow abort, or allocator abort in the sandbox
  kills only the worker. The pool observes the death as `PoolError::Crashed`, discards the
  worker, and spawns a replacement; the parent process and every other session stay healthy.
- **Hard timeouts** — a client-side deadline kills any worker whose turn exceeds
  `request_timeout` (`PoolError::Timeout`), backstopping the sandbox's own resource limits
  and catching hangs those limits cannot see. Synchronous host telemetry processors delay
  enforcement while they run because the timer cannot be polled. When a session has a
  `max_feed_duration` or `max_turn_duration` budget, the default deadline also enforces it from outside the worker,
  each with its own grace (`feed_duration_limit_grace`, `turn_duration_limit_grace`, 1s by default;
  `None` disables that backstop).
  A `max_suspensions` budget is enforced by the pool alone: it counts the suspensions it services
  and ends the feed past the budget with an uncatchable `RuntimeError` in the sandbox.
  `PoolConfig::subprocess` sets neither `request_timeout` nor `checkout_timeout` by
  default; set `request_timeout` yourself for untrusted code.
- **Untrusted workers** — the client treats every frame from a (possibly compromised)
  worker as untrusted: wire decoding validates everything and never panics, and a worker
  that violates the protocol is discarded.
  `PoolConfig::max_decode_bytes` can lower the default 1 GiB per-frame decode
  budget. This excludes wire buffers and host-language conversion; it is not a
  process-memory limit. Exhaustion discards the worker without replaying the request.
  On the remote transport it also caps each message, clamped between 64 KiB and the
  256 MiB frame limit, so a larger one is refused before it is buffered.
- **Worker recycling** — `max_checkouts_per_worker` recycles long-lived workers to bound
  how long a slow leak or a compromised worker survives. It defaults to
  `Some(DEFAULT_MAX_CHECKOUTS_PER_WORKER)` (1000); `None` never recycles. With the
  subprocess transport, `Some(1)` runs every session in a fresh process, which with
  `min_processes > 0` the background refill has usually spawned before the checkout asks.
- **Prewarmed type checker** — `prewarm_type_checker` has each worker build a type checker with
  the builtins resolved at startup and between checkouts, so a session's first type-checked feed skips that
  work; a checkout arriving mid-build waits for it. It costs
  about 6 MiB of allocator-tracked memory per worker, added to the worker's baseline rather than any session's
  `max_memory`; it is not an RSS figure, so cap process memory with OS or cgroup limits. It
  is wasted when sessions do not type-check. Off by default; subprocess transport only.
- **Memory limits** — a session's `max_memory` also caps the worker's live allocations,
  enforced in the worker's own global allocator
  ([`monty-alloc`](https://crates.io/crates/monty-alloc)) plus 4 MB of headroom (32 MB with
  type checking), rather than letting a worker grow the host until the OOM killer
  intervenes. Exceeding it, or a refused allocation, exits the worker with a dedicated code
  so it is reported as `PoolError::Runtime`/`MemoryError` instead of an unclassifiable abort.
  The worker is already dead when the host receives this error.

Ordinary sandbox exceptions leave the session usable.
After a soft memory or time limit, the worker survives but the heap has no correctness guarantees.
Later feeds may still succeed: the duration budgets restart at the next feed, and a soft memory limit does not end
the session either.
Discard it yourself.
A failed restore also discards the worker.

Timeouts kill the single worker PID, not a process group; the Monty sandbox must never spawn subprocesses.
A remote CPython worker needs deployment-level process teardown instead.
The default elapsed-duration backstop trusts the worker's reported execution time: under-reporting can stretch each turn to the
full budget plus grace, but `request_timeout` applies independently.
Both deadlines are polled, so decoding a large reply can delay enforcement.
Host mount I/O runs between turns and is not covered by either deadline; see
[filesystem timeouts](https://github.com/pydantic/monty/blob/main/docs/filesystem.md#io-timeouts-and-cancellation).

## Execution clocks

`PoolConfig::execution_clock` selects `Wall` (default) or `Cpu` for VM budgets and supervisor backstops.
CPU mode uses the VM's thread counter and an independent OS process counter during active turns.
It requires a finite `request_timeout`, which remains a separate wall deadline.
The feed and turn graces use the selected clock and default to one second.
For tight CPU budgets, set graces that allow for compilation and protocol CPU.

```rust
use std::time::Duration;
use monty_pool::PoolConfig;
use monty_types::ExecutionClock;
let mut pool = PoolConfig::subprocess("monty");
pool.execution_clock = ExecutionClock::Cpu;
pool.request_timeout = Some(Duration::from_secs(2));
pool.feed_duration_limit_grace = Some(Duration::from_millis(10));
pool.turn_duration_limit_grace = Some(Duration::from_millis(10));
```

CPU mode replaces budget-derived wall deadlines.
CPU mode needs Linux workers: `Pool::new` rejects it for subprocess pools on other platforms.
A remote pool on any platform can still adopt a Linux server's CPU clock.
When a CPU backstop is active, the pool polls the child's CPU clock every 5 ms during execution turns.
The pool checks a final sample before accepting a reply. Scheduling and OS counter resolution can delay enforcement.
Idle workers and host work between turns do not incur periodic CPU reads.

Live worker reports cannot spend or refund the supervisor's CPU allowance.
Resuming preserves observed feed CPU and its single grace allowance. A new feed resets both.
Host work between turns is outside the measurement window.
CPU exhaustion returns `PoolError::CpuLimit`; the wall deadline returns `PoolError::Timeout`.
Both kill and reap the worker. Clock failures also discard it without weakening enforcement.
CPU mode needs `/proc` mounted for the pool's own PID namespace: at spawn the pool checks `/proc` reports it as the child's
parent, and fails the spawn otherwise.
The pool records the child's `/proc` start time at spawn and checks it before acting on a CPU reading: before killing for
a crossed limit or a clock error, and before charging the final reading to the feed.
A matching start time shows the PID named the child throughout, so ordinary polls skip the check.
If the PID stopped naming the child, for example because something else in the host process reaped it and the PID was
reused, the reading is discarded as a clock failure.
Both mechanisms require the host runtime to make progress.

Snapshots store their clock. A load with another clock fails without consuming the configured session.
Restore seeds consumption from trusted saved VM usage and takes a fresh OS baseline.
Snapshots do not store protocol CPU or spent CPU grace separately.
Local CPU pools reject workers that do not acknowledge the selected clock. Wall mode supports older workers.
Workers reject CPU configuration if the initial thread CPU counter read fails.
Remote servers select the clock through their pool or profile and report it in the configuration reply.
Clients adopt that clock for deadlines; CPU mode requires a finite client `request_timeout`.
CPU profiles need clients that understand the clock metadata to avoid premature wall backstops under contention.
The server does not enforce this requirement; older clients remain accepted.
A missing clock means legacy wall time. The server's local subprocess pool enforces CPU beside the child.
WebAssembly workers support wall mode only.

The independent client `request_timeout` still bounds response latency under contention.
Choose it for the expected CPU budgets and scheduling delays. CPU accounting does not extend this wall deadline.

## Observability

The optional `telemetry` feature records semantic execution for language bindings and other hosts.
The former `telemetry-adapter` feature and `telemetry_adapter` module remain compatibility aliases.
`monty-pool` never selects or shuts down a network exporter or reads exporter credentials; the host SDK owns those
choices and its final flush/shutdown.

Recording happens in the host process, which builds every request and decodes every event
anyway, so both transports are covered and the workers stay uninstrumented. Each instrumented checkout
becomes one session span; each feed is a span held across suspension round-trips, with
a child span per suspension whose duration is the host round-trip. Fed code, inputs, call
arguments and results, exceptions and `print` output are recorded in full — values encoded
the way the Python logfire SDK encodes attributes, capped at 64KB per value — while
snapshot blob contents are never recorded. Load and shutdown spans record only their byte counts.
Supplying an SDK is therefore an
explicit opt-in to recording potentially sensitive values.

The `dump` and `restore` API spans cover the awaited snapshot call, including any initial session configuration and the relay response.
Each API span uses the app context active at the call, or the checkout context if no app span is active.
The `restore` span ends when the call returns, even if the restored execution is suspended.
Its child `load` span stays open across any restored suspensions and parents their callback spans.
Raw forwarding and automatic recovery do not create snapshot API spans.
`monty.turn.duration` and `monty.snapshot.bytes` retain the wire timing and size measurements.
The API spans use standard tracing and OpenTelemetry status. Monty records outcomes under `monty.*`.
Dump failures include bounded error text. The restore API span uses the fixed error status
`restore failed` so its status contains no host paths or snapshot contents.
The configured provider owns vendor-specific metadata.

The adapter configures a process-global Rust pipeline and returns a handle that creates each
checkout's serialized parent context. Span and log records are emitted through
`TelemetryAdapter`. A binding can either receive standard OTLP protobuf batches aggregated by
the Rust pipeline or receive each raw measurement for aggregation by its native SDK. Python,
Node, and third-party bindings retain ownership of their native SDK and exporter. Without the
feature, workers contain no telemetry recorder or telemetry hot path.

### Trace context

When `CheckoutOptions::telemetry` supplies a parent span, the session span is its child.
A feed, restore, or dump started with `TurnOptions::traceparent` is a child of the span it names.
The checkout supplies the fallback parent. Resume calls extend the existing run and suspension spans.
A feed parented that way carries the session span's ID as `checkout_span_id`, when the session span's exported ID
is known (see `TelemetryAdapter::exported_span_context` below).
A remote stream's `traceparent` metadata still names the checkout-time span.

With an in-process Logfire recorder, `TelemetryContext::for_logfire(...).with_root()` starts the recorded session
span in a new trace even when a host span is current. Use `with_parent(...)` to continue a caller's trace.
Snapshot API spans prefer the explicit turn parent, then the current host span, then the checkout's context.

The request the pool sends names the recorder's own span for the turn (the feed's, or a restore's `load`) when
there is one, else the caller's `TurnOptions::traceparent`, so a server that records the session nests its spans under the right one.
A foreign SDK assigns its own span IDs, so an adapter reports them through `TelemetryAdapter::exported_span_context`;
an adapter that cannot, such as one that creates spans asynchronously, leaves the caller's value on the request.

A peer that records spans names its span for each suspension in `WorkerEvent.traceparent`.
The pool surfaces it as `traceparent` on `TurnEvent::FunctionCall`, `OsCall`, `NameLookup` and `ResolveFutures`, and on
each `StreamedCall`.
`Checkout::callback_context` and `StreamedCall::callback_context` return the recorder's suspension span, which is then a
child of the peer's, or without a recorder the peer's span as a remote context.
`telemetry::remote_suspension` reads the peer's span from either, for a host that cannot resolve the recorded span
(one recording logs without a tracer).

A pool recording without a `TelemetryAdapter` (`TelemetryContext::for_logfire`) sets the field on the events it
returns, `Checkout::turn_raw`'s included, which is how a server built on the pool names its spans to its clients.
A pool recording through an adapter answers the event itself, so it leaves the peer's value in place.
A malformed value from a peer is dropped, as is any value from a subprocess worker, which never records spans.

### Metrics

The same handle yields a `Metrics` for `PoolConfig::metrics` — as does
`Metrics::for_logfire` for a Rust host. `Metrics::for_logfire` records directly into the Rust
host's configured Logfire instruments. A language adapter either records into the statically
linked SDK or streams raw measurements to the foreign host. Either turns on the aggregate side:
pool health
(`monty.pool.workers.live`, `monty.pool.workers.idle`,
`monty.pool.workers.suspended`, `monty.pool.checkout.wait`, `monty.pool.worker.terminated`,
`monty.pool.session.duration`, `monty.pool.session.resumed`) and per-turn cost (`monty.run.duration`,
`monty.run.execution_time`, `monty.turn.duration`, `monty.run.suspensions`,
`monty.ext.call.duration`, `monty.snapshot.bytes`, `monty.print.bytes`,
`monty.wire.frame.bytes`).
`monty.pool.session.duration` uses `ok` for a clean finish, `error` when the worker is lost, and `abandoned` when a
live checkout is dropped.
`monty.pool.session.resumed` counts auto-resume attempts: `ok`, or why the reload failed (`exhausted`,
`disconnected`, `refused`, `shutdown`, `mismatch`, `configuration`, `timeout`, `cpu_limit`, `error`).
`configuration` means the new server is incompatible with the client settings.

Two differences from the spans above. Metrics cover **every** checkout, not only the ones a
host gave a parent context — an aggregate over traced sessions alone would be misleading —
and they record no sandbox-supplied values at all: every attribute is a closed set, so a
called function's name (under any outcome — a host lookup that is a callable resolves
anything), an exception class and any path are all left out rather than becoming a time
series each. The one name recorded is an os call's, which comes from the protocol's own
fixed set. The subtraction worth knowing: `monty.run.duration` minus
`monty.run.execution_time` includes host and transport overhead. In CPU mode, the difference also
includes descheduling and CPU throttling.

Metric attributes deliberately never identify a pool. The worker up/down counters therefore
total over all pools recording into the same host meter, and a dropped pool subtracts its
remaining contribution.

`configure_telemetry_adapter` delivers aggregated `ExportMetricsServiceRequest` protobufs
through `TelemetryAdapter::export_metrics`; its flush path should call
`TelemetryAdapterHandle::force_flush`. `configure_telemetry_adapter_with_host_metrics` instead
delivers every `Measurement` through `TelemetryAdapter::record_metric`, allowing the foreign
SDK's views, readers, temporality, and exporters to apply. The adapter method is called
synchronously, but a language bridge may queue the measurement before invoking its SDK and must
drain that queue before the SDK is flushed or shut down. Both callbacks default to dropping their
input so adapters that do not support metrics continue to work.

## Transports

- **Subprocess** (`PoolConfig::subprocess`) — spawn local `monty subprocess` workers over
  framed stdio. These are the poolable workers: prewarmed, reused across checkouts, and
  replaced on crash.
- **Remote** (`PoolConfig::remote`) — reach a remote worker through a relay over gRPC at an
  `http://`/`https://` URL (`ws://`/`wss://` are read as those two). The pool holds one
  HTTP/2 connection, dialed lazily and reconnected by tonic when it drops, and each
  checkout opens one `MontySession.Session` stream on it. An `https://` server's certificate
  is verified against the operating system's trust store, not a root list bundled into the
  binary: the Security framework on macOS and CryptoAPI on Windows, which also apply the OS's
  revocation data, and the distro's CA bundle on Linux, where the chain is checked without
  revocation; a Linux host with no CA bundle cannot make an `https://` pool. A stream the server never took
  — it sent `GOAWAY` as it drained, refused the stream, or closed the connection before
  the stream was sent — is opened again, up to twice, within the same `request_timeout`. These workers are single-use:
  a fresh stream per checkout, never returned to the pool. `pre_warm` (0 by default) keeps that many
  open and ready, sharing `max_processes` with those checked out: `Pool::new` opens them, failing if
  one cannot open (in the background when `pre_warm_wait` is off, where a failed open is retried with
  the refill backoff), and each is replaced when a checkout takes it. One checkout per session already
  dialing waits for it rather than dialing. The pool calls `pre_warm_metadata` for each one it dials,
  and a checkout takes one only if it was dialed with that checkout's `CheckoutOptions::metadata`
  (the trace metadata below aside); otherwise it closes the ready sessions unused and dials for
  itself (at `max_processes`, after waiting for the server to end one of them). `finish` half-closes
  the stream and returns at once, but its `max_processes` slot is freed only when the server
  ends the stream (or after a second), so a full pool does not open its next stream while the
  server still counts the last one. At most `max_processes` closed streams wait like this;
  a close past that resets its stream and frees its slot at once, as does discarding a
  worker after a timeout or limit. Isolation is the remote host's responsibility — a remote crash is observed as the stream ending.
  `Pool::checkout_with` takes `CheckoutOptions::metadata`, extra request metadata
  for that checkout's stream — e.g. a token for a relay in front of the worker. Every
  stream carries `user-agent: monty-pool/<version>` (tonic appends its own), and with the
  `telemetry` feature the `traceparent` (and `tracestate`) of `CheckoutOptions::telemetry`,
  so server-side spans join the caller's trace; a `metadata` entry replaces the
  trace metadata and is put in front of the user agent. That metadata names the span current
  at checkout; each feed and restore names its own span in the request (see [trace context](#trace-context)). A `Ping` event from the server is
  answered with a `Pong` request by the transport, even while the checkout sits idle, so a
  relay behind a proxy can tell a quiet client from a vanished one; the answer follows the
  events read before the ping, so a server pings between turns, where a slow host callback
  cannot delay it. A ping over 64 bytes, or more than ten in any one second, ends the stream as
  a transport failure. `PoolConfig::keep_alive` (five minutes by default, the fastest cadence a
  gRPC server's default policy permits; `None` for none) adds an HTTP/2 `PING` on the first
  hop while streams are open. `PoolConfig::request_timeout` (30 s when unset) also bounds
  opening a stream, from a cold dial through the server's admission.

A stream ended mid-session reports `PoolError::Disconnected`.
Its optional `remote` details retain the first recorded failure: the gRPC status the server ended the stream with
(code, message, and the `RemoteCause` it named in its `monty-cause` trailer), or the transport error.
A server refusing a stream before admitting it — at capacity, or rejecting the caller for missing credentials
(`unauthenticated`) or for a valid credential that does not allow the requested project or profile
(`permission_denied`) — fails the checkout with
`PoolError::Refused`, whose `refusal` keeps that status structured (code, message and `RemoteCause`); a dial that
fails or times out is `PoolError::Connect`, with a status code when the server sent one.
Disconnect messages include the server's status, `RemoteCause` and message, or the transport error.
Refusal messages include the server's status, `RemoteCause` and message.
Refusal details include `retry_after`, parsed from `Retry-After` delay-seconds or an HTTP date and capped at one hour.
`retryable()` is true for `RESOURCE_EXHAUSTED` and `UNAVAILABLE`, not credential errors.
The pool retries checkout once before admission when the server sends a single valid `Retry-After` of at most two seconds.
The wait is the greater of the server delay and 100 ms, plus up to 250 ms of jitter.
The wait and retry share a five-second budget and respect the original checkout and dial deadlines. A retry timeout returns the original refusal.
An incompatible CPU-mode server configuration returns `PoolError::Configuration`, naming `request_timeout`.
Malformed request metadata names or values also return `PoolError::Configuration` before any connection attempt,
as does `Pool::new` for an invalid pool size or an unusable local CPU-clock setting.
A status whose cause is `out_of_memory` is reported as the `MemoryError` a local out-of-memory kill raises, and one
whose cause is `server_shutdown` as `PoolError::Shutdown` with nothing to load.
The status message is unverified text, and a disconnect does not establish whether the request ran.
A draining server can instead return `PoolError::Shutdown`, naming what to load the session from when it could store
it.
The interrupted request did not run, but restoring a suspended dump repeats its host call, which may already have
had side effects; callbacks used this way should be idempotent.
A local subprocess claiming shutdown is a protocol violation.

A remote that supports persistence names sessions with an opaque ID, `Checkout::session_id`, set once the
session opens (call `Checkout::open` to open it before any request);
`ReplConfig::persistence` asks it to store the session or not, and subprocess workers ignore both.
`ReplConfig::profile` names a server-side profile to run the session under; it is sent in `Configure` as-is, and
subprocess workers ignore it too.
`Checkout::restore` can accept this ID instead of dump bytes to restore a session's state after a disconnect, whether
intentional or due to parking from e.g. an idle timeout or a remote restart.
The remote is free to determine what `Checkout::restore` will do, for example it may lock the existing session to
other consumers or it may issue a new session.
A remote without persistence refuses `Checkout::dump` and `Checkout::restore` with `PoolError::Runtime`, and the
session carries on.
With `PoolConfig::auto_resume` (the default), a shutdown answering a named session's request is not returned: the
checkout opens a new stream, loads what the `ShutdownDump` named into a new session, re-sends the request and adopts the new
session's ID.
The session's host-counted suspension and sleep totals carry over, so a shutdown grants no extra allowance.
It returns the original `PoolError::Shutdown` if the shutdown named nothing to load, if the new connection fails, or
if the new session is not in the state the old one was in at the shutdown.
The new stream reuses the checkout's original request metadata, so a short-lived token in it can make the resume fail.
A bare disconnect is never resumed, since the request may have run.

Before type checking a feed, `import_stubs` requests host module stubs once per module per session.
Answer with a dict of dotted module paths to `.pyi` source or `None` for host modules without stubs.
Omit names the host does not serve, or use `NotHandled` if it serves none of the requested modules.
In a feed with mounts, `import_stubs` can also ask for one module with a search path.
Read `ImportArgs::candidates_with_stubs(true)` in order through `Checkout::read_from_mounts`.
Answer with the first `ModuleFile` or `Error`, skipping `Missing` and `NotHandled` reads; answer `NotFound` if all candidates miss.
`typing.get_type_hints()` of a host function or class asks the host with `OsFunctionCall::GetTypeHints`,
naming the function or the `ClassType` id; answer with a dict of hints, or `NotHandled` for `{}`.

## Monty crates

- [`monty`](https://crates.io/crates/monty) — the core interpreter: Python parser, bytecode VM, and sandbox.
- [`monty-types`](https://crates.io/crates/monty-types) — the shared boundary data types (values, exceptions, OS calls, resource limits) hosts use without linking the interpreter.
- [`monty-fs`](https://crates.io/crates/monty-fs) — host-side filesystem mounts: maps virtual sandbox paths to real host directories.
- [`monty-runtime`](https://crates.io/crates/monty-runtime) — the `monty` binary: REPL, file runner, and subprocess worker mode.
- [`monty-pool`](https://crates.io/crates/monty-pool) — an elastic pool of crash-isolated `monty` worker subprocesses. **this crate**
- [`monty-proto`](https://crates.io/crates/monty-proto) — the protobuf wire protocol spoken between clients and workers.
- [`monty-type-checking`](https://crates.io/crates/monty-type-checking) — type checking of sandboxed code, powered by [ty](https://docs.astral.sh/ty/).
- [`monty-typeshed`](https://crates.io/crates/monty-typeshed) — the trimmed typeshed stubs describing the stdlib subset Monty implements.
- [`monty-macros`](https://crates.io/crates/monty-macros) — the proc macros behind `monty`'s argument parsing.
