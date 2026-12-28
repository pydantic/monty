# Resource limits

Set resource limits at checkout to bound how much memory or execution time sandboxed code can use.

=== "Python"

    ```python
    from pydantic_monty import Monty, MontyRuntimeError

    limits = {
        'max_memory': 10_000_000,
        'max_feed_duration_secs': 1.0,
        'max_recursion_depth': 100,
    }

    with Monty() as pool:
        with pool.checkout(limits=limits) as session:
            try:
                session.feed_run('x = [0] * 100_000_000')
            except MontyRuntimeError as exc:
                print(exc.display(format='type-msg').split(':')[0])
                #> MemoryError
    ```

=== "TypeScript"

    ```ts
    import { Monty, MontyRuntimeError } from '@pydantic/monty'

    const limits = {
      maxMemory: 10_000_000,
      maxFeedDurationSecs: 1,
      maxRecursionDepth: 100,
    }

    await using pool = await Monty.create()
    await using session = await pool.checkout({ limits })
    try {
      await session.feedRun('x = [0] * 100_000_000')
    } catch (err) {
      if (!(err instanceof MontyRuntimeError)) throw err
      console.log(err.display('type-msg').split(':')[0]) // MemoryError
    }
    ```

## Settings

| Python setting               | What it controls                                                 | Default  |
| ---------------------------- | ---------------------------------------------------------------- | -------- |
| `max_memory`                 | Session allocations in the worker, in bytes                      | No limit |
| `max_feed_duration_secs`     | Execution time per feed, in seconds                              | No limit |
| `max_turn_duration_secs`     | Execution time between host round trips, in seconds              | No limit |
| `max_recursion_depth`        | Nested Python calls                                              | 1000     |
| `max_suspensions`            | Calls and other events that need the host, per session           | 1000     |
| `max_total_sleep_secs`       | Cumulative system sleep time, in seconds                         | No limit |
| `max_os_duration_secs`       | Host time servicing one OS call from a mount, in seconds         | 5        |
| `max_total_os_duration_secs` | Host time servicing a session's OS calls from mounts, in seconds | 60       |
| `gc_interval`                | Allocations between garbage collections                          | 100,000  |

Every setting is optional; passing `None` is the same as omitting it.
Recursion and suspension limits, the two OS call time limits and garbage collection cannot be disabled from Python or JavaScript.

JavaScript uses `maxMemory`, `maxFeedDurationSecs`, `maxTurnDurationSecs`, `maxRecursionDepth`, `maxSuspensions`, `maxTotalSleepSecs`, `maxOsDurationSecs`, `maxTotalOsDurationSecs` and `gcInterval`.
Rust uses [`monty_types::ResourceLimits`](api/rust/monty-types.md#resourcelimits), with `Duration` fields `max_feed_duration`, `max_turn_duration`, `max_total_sleep`, `max_os_duration` and `max_total_os_duration`.
In Rust the two OS call limits are `Option`s, and `None` removes the limit.

## Cooperative checks

The interpreter polls resource usage at checkpoints so it can report a limit error before the worker exits.
When finer-grained polling would add significant overhead, native operations may check less often or rely on the subprocess hard limits.
If a hard limit fires first, the worker can exit and the session is lost.

Memory-intensive operations generally check the memory budget so they can raise `MemoryError` in the interpreter.
Native operations that run in linear time over existing inputs may skip time checks for performance, allowing a limited overrun of the time budget.

## Memory

`max_memory` counts live bytes requested through the worker's allocator for the session, including compiled code, temporary values and type checking.
Prewarmed type-checker state is outside the session budget.
The limit does not cover memory outside the allocator, such as thread stacks, or memory in the host process.
When the host and local workers share a container, use `max_processes` (`maxProcesses` in JavaScript) to cap the number of workers.
Size the container for the host and all workers together, including each worker's baseline, headroom above `max_memory`, and memory outside the allocator.

Monty can reject oversized operations before allocating, for example `'x' * 10**12`, or while building a large result, such as `repr()`, `json.dumps()` or `re.findall()` output.
The worker can still terminate if memory use rises too quickly to report a soft `MemoryError`.
This can happen while handling large inputs, type checking, or restoring a snapshot into a checkout with a smaller budget.
Leave room for values crossing to the host: a result or callback argument may need several times its size while it is being transferred.

If `readlines()` exceeds the soft memory limit while building the result, the stream position is unchanged.

A local subprocess worker that exits out of memory reports `MemoryError` and loses the session; WebAssembly reports [`MontyCrashedError`][pydantic_monty.MontyCrashedError].
An allocation failure can also terminate a worker with no configured memory limit.
Avoid budgets near 4 GiB on WebAssembly, where they may not be enforced.
For remote sessions, the client forwards `max_memory` but cannot enforce or verify it.
Confirm the server's memory policy before relying on the limit.
For direct Rust interpreter use, [configure the allocator](quickstart/rust.md#resource-limits) before setting `max_memory`.

## Time

Both duration limits count the time Monty spends executing sandbox code.
A feed can span many turns: its budget starts at each `feed_run`, while the turn budget starts again each time execution resumes after a host round trip.
If both budgets are exceeded at the same check, Monty reports the feed limit.
A turn that finishes after its budget expires can return `TimeoutError` instead of its result or the exception raised by the sandbox code.
There is no lifetime execution budget for a session, and sandbox code cannot inspect the remaining budget.

Initial parsing and compilation do not count toward execution time, but compilation by `eval()` and `exec()` does.
If a feed starts executing, its compiled code counts toward `max_memory` for the rest of the session, even if it raises.
An `await` that does not consult the host stays within the current turn; a host name lookup starts a new turn on resume even if it did not resolve the name.
Rust's `MontyRepl::call_function` starts a new feed and a new turn.

Waiting for host functions, OS callbacks or [sleeps](#sleep) does not spend either duration budget.
Set deadlines on host callbacks separately if you need to bound how long they can wait.

[Snapshots](snapshots.md) preserve time already spent in an unfinished feed.
They do not preserve a turn's time budget because they are taken between turns.

### Host-side backstops

Native operations can run past a duration limit before Monty raises `TimeoutError`.
The pool can terminate a worker if either of these deadlines expires first:

- **`request_timeout`** is a wall-time deadline for one turn, not the entire feed.
    If it expires, Python raises [`MontyCrashedError`][pydantic_monty.MontyCrashedError] with `timed_out=True`, JavaScript raises `MontyCrashedError` with `timedOut: true`, and Rust returns [`PoolError::Timeout`](api/rust/monty-pool.md#poolerror).
    Set a feed duration limit as well for code that suspends repeatedly.
- **Duration backstops** give the worker time to raise `TimeoutError` before the pool terminates it.
    Configure the grace period with `feed_duration_limit_grace` and `turn_duration_limit_grace` (`feedDurationLimitGrace` and `turnDurationLimitGrace` in JavaScript).
    Each defaults to 1 second; `None` (`null` in JavaScript) disables that backstop without disabling the sandbox limit or `request_timeout`.

Neither backstop covers [host mount I/O](filesystem.md#io-timeouts-and-cancellation).
The [system sleep cap](security/architecture.md#waiting) is separate from `request_timeout`.

### CPU execution clock

The default execution clock is wall time.
CPU mode counts time spent executing rather than time spent waiting to be scheduled, and is supported by Linux subprocess workers only.
If the worker loses access to its CPU clock during execution, it charges elapsed time for the affected interval.
A snapshot must be resumed with the same clock; legacy snapshots use wall time.

Select `Monty(execution_clock='cpu', request_timeout=2)` in Python, `Monty.create({executionClock: 'cpu', requestTimeout: 2})` in JavaScript, or set the clock and timeout on [`PoolConfig`](api/rust/monty-pool.md#poolconfig) in Rust.
A local CPU-mode pool needs a finite `request_timeout` and access to `/proc`.
For remote sessions the server selects the clock and the client cannot override it.
A CPU-mode server requires a finite client `request_timeout`; Python and Node default to 10 seconds, and Rust has no default.
The timeout remains a wall-time deadline even in CPU mode and can expire first under contention.
Use a client that supports CPU mode to avoid premature wall-time backstops.

## Sleep

`max_total_sleep_secs` limits cumulative sleep in system sleep mode.
A sleep counts for its capped duration before the host waits, even if an `asyncio.sleep()` is cancelled early.
A sleep that would exceed the budget raises an uncatchable `TimeoutError` and reports the total including the refused sleep.
Snapshots preserve the amount already spent.
Sleeps in `'call_host'` mode and sleeps during a non-suspending Rust `MontyRun::run` do not count.
See [sleep modes](limitations/time.md) for behavior visible to sandbox code.

## OS call time

Filesystem calls that a [mount](filesystem.md) answers run on the host, while the execution clock is paused.
Two limits bound that work, and neither is sent to the worker.

`max_os_duration_secs` bounds one call.
A directory listing, a scan (`os.walk`, `os.scandir`, `Path.glob`) and an overlay directory rename check it as they work, and raise a catchable `TimeoutError: OS call exceeded its time limit` in the sandbox, unless the call also ran out the total below.
A glob raises it instead of returning the matches found so far.

`max_total_os_duration_secs` bounds the time all such calls take over a checkout.
A call may take no longer than what is left of it.
Once it is spent, the next call a mount would answer ends its feed with an uncatchable `TimeoutError: OS call total time limit of 60s exceeded`.
The session stays usable, but the budget stays spent and is not restored by loading a snapshot.

A call that checks neither limit, such as one blocked on a stalled network filesystem, is abandoned one second after its limit by default.
Rust hosts set that grace with `PoolConfig::os_call_limit_grace`, where `None` leaves a stalled call to block its feed.
The pool then kills the worker and the host sees the same crash as for `request_timeout`.
Calls your own `os=` handler answers are not timed.

## Recursion

`max_recursion_depth` bounds nested Python calls.
The default is 1000; sandbox code cannot change it with `sys.setrecursionlimit()`.
`RecursionError` is catchable and does not invalidate a session.

Synchronous callbacks have a lower, fixed limit.
It applies when `sorted()` consumes a `map` or `filter`, to key functions passed to `sorted`, `min` and `max`,
and to recursive `__repr__` and `__str__` calls.
Descriptor binding and other internal calls also have a separate limit of 1024 active calls per task.
[Pydantic schema building and validation](limitations/pydantic.md) use a fixed native depth limit in addition to `max_recursion_depth`.
Deeply nested operations such as comparison, `repr()` and `copy.deepcopy()` can terminate a worker before raising `RecursionError`, especially in WebAssembly.
Set a lower `max_recursion_depth` to help the recursion check fire first.

## Suspensions

`max_suspensions` bounds host interactions over a checkout, including host functions and objects, OS calls, name lookups and future resolution.
Each attempt to import an uncached [module from a file](limitations/modules.md#modules-from-files) and each round trip to resolve futures counts separately.
[Async host functions started without waiting](host-functions.md#starting-calls-without-waiting) also count.
The first interaction over budget is not sent to the host; it ends the feed with an uncatchable `RuntimeError`.
Sandbox code cannot inspect the remaining count.

Async calls whose results the host has not yet sent back share a per-feed argument budget of 256 MiB by default.
The budget is a quarter of the per-frame decode budget (`max_decode_bytes` on [`AsyncMontyRemote`][pydantic_monty.AsyncMontyRemote]).
A call over that budget does not reach the host and ends the session.

Restoring a snapshot resets the count but keeps the saved limit, capped by any limit set on the restoring checkout.
A host driving the interpreter directly must [enforce the count itself](quickstart/rust.md#host-functions-and-pausing).

## Worker recycling

Local pools replace workers after 1000 checkouts by default.
Use `max_checkouts_per_worker` (`maxCheckoutsPerWorker` in JavaScript) to change the count: `0` and `1` give every checkout a fresh worker; `None` (`null`) disables recycling.
Remote checkouts are single-use, so the setting does not apply.

## Import stubs

An import-stubs reply has a separate 64 MiB estimated storage budget for module names, source text and generated paths.
Shared text and duplicate entries count separately; `None` entries are free.
A type-checked feed can discover up to 128 module candidates and read up to 16 MiB of `.pyi` and `.py` source.
Requests for those files count toward `max_suspensions`.

## What is not covered

- **Messages and host-side allocations:** Protocol [message limits](limitations/host-values.md#message-size) are separate.
    Memory retained by [host objects](host-objects.md#values-returned-by-methods), host callbacks and print collectors does not count toward `max_memory`.
    [`CollectString`][pydantic_monty.CollectString] and [`CollectStreams`][pydantic_monty.CollectStreams] default to a 10 MiB cap.
- **Filesystem and entropy:** [Mounts](filesystem.md) have their own memory limits.
    Python's [`OSAccess`][pydantic_monty.OSAccess] defaults to a 50 MB cap on in-memory files and a 1 MiB cap per entropy request.
    Custom host callbacks must apply their own limits.
- **Format-specific limits:** [JSON](limitations/json.md) and [TOML](limitations/tomllib.md) nesting limits apply independently of `max_recursion_depth`.

## After a limit fires

Sandbox code cannot catch memory or execution time limit errors.
The per-call [OS call time](#os-call-time) limit is the exception: its `TimeoutError` is catchable and leaves the session usable.
Discard the session after either error, even if the checkout still accepts another feed: Monty does not guarantee that session state remains valid.
If the worker was terminated, the session is already lost.

A suspension-limit error ends only the feed; the session remains usable but cannot suspend again.
A caught `RecursionError` does not stop execution.
