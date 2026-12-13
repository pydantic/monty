# `asyncio` module and `async` / `await`

`async def` functions can suspend on `await`, and the host drives long-running
external calls. The sandbox schedules its own tasks; host event loops execute external coroutines.

## Module surface

The `asyncio` module exposes the following functions, types and constants.

- `asyncio.run(coro)` — runs a coroutine to completion. Returns the value
    the coroutine `return`s, or re-raises an exception from it.
- `asyncio.gather(*awaitables, return_exceptions=False)` — runs awaitables concurrently and returns
    a list of results in argument order. With `return_exceptions=True`, catchable child failures
    are returned as exception objects. Host termination and resource-limit errors remain terminal.
- `asyncio.create_task(coro, *, name=None)` — schedules a coroutine, or adopts
    a pending host future, as an `asyncio.Task`. See
    [below](#asynciotask-and-create_task).
- `asyncio.wait(fs, *, timeout=None, return_when=ALL_COMPLETED)` — waits for
    `Task`s and host futures, returning `(done, pending)` sets. See
    [below](#asynciowait).
- `asyncio.sleep(delay, result=None)` — waits as the session's `sleep` setting
    says, then produces `result`. See
    [below](#asynciosleep-waits-at-the-call-not-at-the-await).
- `asyncio.Task` — the type returned by `create_task`; constructing one
    directly is not supported.
- [`asyncio.TaskGroup`](#public-taskgroup-subset) — waits for a group of tasks on context exit.
- [`asyncio.Queue`](#public-queue-subset) — a FIFO queue with optional capacity.
- [`asyncio.CancelledError`](#task-cancellation) — a direct subclass of `BaseException`.
- `asyncio.InvalidStateError` — raised by `Task.result()` and `Task.exception()`
    while the task is pending.
- `asyncio.FIRST_COMPLETED`, `asyncio.FIRST_EXCEPTION` and
    `asyncio.ALL_COMPLETED` — the `wait` completion constants.

Not implemented (raise `AttributeError`):

`wait_for`, `shield`, `to_thread`,
`new_event_loop`, `get_event_loop`, `get_running_loop`, `current_task`,
`all_tasks`, `Lock`,
`Semaphore`, `Event`, `Future`, `timeout`,
`timeout_at`, `Timeout`, `as_completed`, `iscoroutine`, `ensure_future`,
the whole `asyncio.subprocess` / `asyncio.streams` / `asyncio.protocols`
surface.

## `async def` / `await`

- `async def` functions and `await` work; coroutines can call each other.
- **Coroutines are single-shot.** Awaiting the same coroutine object twice
    raises `RuntimeError`. Store the *result*, not the coroutine, if you need
    it again.
- `await` on a non-awaitable raises `TypeError`.
- `async for` is **rejected at parse time** (see [language.md](language.md)).
    Async iteration is unsupported.
- `async with` accepts TaskGroup or a simple user-class instance with class-level
    `__aenter__` and `__aexit__` methods returning supported native awaitables.
    [`contextlib.asynccontextmanager`](contextlib.md) also supports async generator bodies with a single yield.
    Missing async methods raise `AttributeError`; non-instance managers raise `TypeError`.
    Exit receives `None` instead of a traceback object, and `__aexit__` is looked
    up again at exit, as with [ordinary context managers](with.md).
- Async comprehensions (`[x async for x in ...]`) are rejected at parse
    time.
- There is no `__await__` protocol. Awaitables are only the things Monty
    knows internally: coroutines from `async def`, gather futures, wait futures,
    `Task`s, and external function call futures returned by host bindings.

## `asyncio.Task` and `create_task`

`create_task(coro, *, name=None)` wraps a coroutine in a `Task` and makes it
runnable; the body first runs when the scheduler next switches tasks, not during
the call. A task can be awaited from several coroutines, and awaiting a finished
task returns its cached result (or re-raises its cached exception).

`name` is converted with `str()`. `get_name()` and `set_name()` work, and
`repr()` follows CPython's `<Task pending name='...'>` /
`<Task finished name='...'>` shape. `done()`, `result()`, `exception()` and
`cancelled()` report the task outcome.
Monty allows `create_task` at the top level without checking for a running event loop.
Dropping the last handle to a failed task produces no "Task exception was never retrieved" warning.

`context=` and `eager_start=` are rejected as unexpected keyword arguments;
`create_task` accepts only `name`.

These `Task` attributes raise `AttributeError`: `cancelling`, `uncancel`,
`set_result`, `set_exception`, `add_done_callback`, `remove_done_callback`,
`get_stack`, `print_stack`, `get_loop` and `get_context`. (`add_done_callback`
appears in CPython's single-awaitable `wait()` error, which Monty reproduces
verbatim.)

Automatic names are `Task-N`, starting at `Task-2` because the running task is
`Task-1`. `gather()` does not create `Task` objects, so its children consume no
numbers: after `gather(f(), f())`, CPython's next `create_task` is `Task-4`
while Monty's is `Task-2`.

A host future returned by an external binding is also accepted. It is adopted
rather than spawned: resolving the host call completes the `Task`. In Monty such
a future's `type(...).__name__` is `coroutine`, where CPython reports `Future`;
`wait`'s single-awaitable error still names it `Future`, matching CPython.
An already-resolved or already-failed host future starts the task in that state.

A `wait()` future is accepted too. It is adopted like a host future: creating
the task commits the wait immediately, and the wait result completes the
`Task`. A catchable invalid wait is stored as the task's failure and raised
when the task is awaited, not from `create_task`; a terminal error such as a
resource limit aborts `create_task` instead.

Because the wait is committed by `create_task`, its result is computed before
any queued task runs: `create_task(wait(tasks, timeout=0))` reports every
not-yet-finished input as pending, where CPython's task would first let the
already-ready tasks step.

Constructing `asyncio.Task(...)` directly is unsupported, and `asyncio.Task[int]`
raises `TypeError: type '_asyncio.Task' is not subscriptable` where CPython
returns a generic alias.

### Task cancellation

`task.cancel()` and `task.cancel(None)` both deliver `asyncio.CancelledError('guest')` to a coroutine.
Monty converts other messages to text, so `task.cancel(msg=42)` delivers `CancelledError('42')`.
Repeated calls send no further signals.
A task that catches the exception can return a result, but it can no longer create tasks.
On a cancelled task, `result()` and `exception()` repeatedly raise the same exception object.

Cancelling a task that awaits another task forwards the request and waits for the other task's outcome.
Cancelling a task created from a host future revokes its pending reply.
Cancelling a task created from `wait()` leaves the inputs running.

If cancellation first arrives during [protected cleanup](#host-cancellation-and-protected-cleanup), an unhandled
body or cleanup exception remains the task's outcome.
In that case `exception()` returns the error and `cancelled()` is false.
If the body error was caught or suppressed, cancellation takes precedence over a successful return or further body work.

## Public TaskGroup subset

Only the task that entered `async with asyncio.TaskGroup() as group` can add children or exit the group.
`group.create_task(coro)` accepts one positional coroutine and no keywords.
Invalid calls to add a child raise `RuntimeError` and leave a retained coroutine open.
Explicit `__aenter__` and `__aexit__` calls and group introspection are unsupported.
Awaiting a finished group directly replays its exit result or error, where CPython raises `TypeError`.

A child failure other than cancellation interrupts the body and cancels siblings.
The group waits for [protected cleanup](#host-cancellation-and-protected-cleanup) before raising.
Each nested group tracks its own children.

Monty raises `RuntimeError` with a tuple of exception objects in `args[0]`.
The tuple includes body and cleanup errors, with undelivered `gather` errors before child errors in creation order.
Nested groups retain their nested `RuntimeError` tuples.
The interruption used to wake the parent is excluded.
The host receives type and message summaries for all retained errors, without the guest objects.
Exception groups, `except*`, cancellation counters and special handling for `KeyboardInterrupt` and `SystemExit`
are unavailable.

## Host cancellation and protected cleanup

Host cancellation reaches all live tasks and ends the run even if a task catches `asyncio.CancelledError`.
The first reason wins, including an empty string.
A host call in a `finally` block or an async context exit still receives its reply, including any catchable error.
Cancellation requested during cleanup is delivered after the outermost protected block, before the next statement,
host request or pending return.

A `gather` started during protected cleanup waits for all its children, nested calls and cleanup before raising its
first error.
Repeated cancellation leaves those waits intact.
The host must keep driving the run and answering cleanup requests.
Discarding a [snapshot](../snapshots.md#what-restoring-does-and-does-not-carry) runs no Python cleanup.

## `asyncio.wait`

`wait(fs, *, timeout=None, return_when=ALL_COMPLETED)` returns `(done, pending)`
sets of `Task`s and host futures. `fs` is truth-tested when the future is first
awaited: a falsy argument raises
`ValueError: Set of Tasks/Futures is empty.` before iteration, matching
CPython's `if not fs`. A truthy empty iterator is collected and then raises the
same error here, where CPython raises `AssertionError: Set of Futures is empty.`

Only `Task`s and host futures are accepted. A `gather()` future is rejected,
where CPython accepts any `Future`. A single awaitable raises
`TypeError: expect a list of futures, not <type>`. A coroutine inside the
iterable raises
`TypeError: Passing coroutines is forbidden, use tasks explicitly.`, and any
other element fails with
`AttributeError: '<type>' object has no attribute 'add_done_callback'`.
Duplicate inputs are deduplicated by identity.

`return_when` accepts values equal to the three module constants, matching
CPython's membership test; any other value raises
`ValueError: Invalid return_when value: <value>`. A timed-out wait
returns the tasks still pending instead of raising. `timeout` is converted and
its timer starts when `wait()` is called, not at the first `await`, matching
the early-start behaviour of [`sleep`](#asynciosleep-waits-at-the-call-not-at-the-await).
Zero, negative and NaN timeouts expire immediately. Under the `'system'` sleep
setting the timeout is capped like a sleep: ten seconds by default, so
`timeout=3600` fires after ten seconds unless the host raises the cap.

Because the timer starts at the call, a host that answers sleeps inline (standard
Rust execution, the CLI, sync `call_host` handlers) blocks inside `wait()` for
the whole timeout before any task runs, even when the inputs would finish at
once. The timer is a sleep like any other: it counts against `max_suspensions`
when it suspends and, under `'system'`, against `max_total_sleep` for its full
length, even if the wait completes early.

A host rejection of the timeout timer counts as an elapsed timeout whether the
host answers with a future or an inline sleep result.

The returned value is a single-use wait future, like CPython's `wait` coroutine:
awaiting it twice raises `RuntimeError: cannot reuse already awaited coroutine`.
Unlike a CPython coroutine it is unhashable: `hash(asyncio.wait(...))` raises
`TypeError: unhashable type: 'coroutine'`.
Tasks in the `fs` list may be waited again in later `wait` calls.

Completion sets can differ when several inputs become ready before the waiter
resumes. CPython drains every ready callback before returning, so it may report
all of them in `done`; Monty resumes the waiter after the first, so another
ready input can still be in `pending` and not yet `done()`. Awaiting it normally
finishes it.

## `asyncio.sleep()` waits at the call, not at the `await`

CPython's `asyncio.sleep()` returns a coroutine that does nothing until it is
awaited. Monty starts waiting at the call; `await` produces `result` when the wait finishes.
The session's `sleep` setting determines concurrency (see [time.md](time.md)):

- `'system'`: all pools answer with futures, so gathered sleeps overlap and sibling tasks can run meanwhile.
    Standard Rust execution and the CLI wait inline, making gathered sleeps sequential.
    Other ready tasks run after the inline wait returns, not during it.
    An immediately awaited sleep may be answered eagerly if no other task can run.
- `'call_host'`: async handlers in `AsyncMonty` and JavaScript allow gathered sleeps to overlap.
    `OSAccess` is async by default under `AsyncMonty`.
    Sync handlers, including `Monty` callbacks, wait sequentially; results are unchanged.
- `'zero'`: the awaitable settles immediately; awaiting it still lets ready sibling tasks run once.
    Zero-delay system sleeps also settle without a round trip.
    Under `'call_host'`, a handler returning a pending future allows sibling tasks to run even for zero delay.

Suspending sleeps count against `max_suspensions`; system sleeps also count against `max_total_sleep`.
Waiting consumes neither execution-time limit (see [time.md](time.md)).

What follows from waiting at the call:

- `asyncio.sleep(...)` whose result is never awaited has still started the
    wait, where CPython runs nothing and warns that the coroutine was never
    awaited.
- A bad `delay` raises at the call rather than at the `await`. The error is the
    one CPython's `delay <= 0` produces —
    `TypeError: '<=' not supported between instances of 'str' and 'int'` — but it
    surfaces one step earlier.
- The value is a future rather than a coroutine, though `type(...).__name__`
    is `coroutine` either way. Its `repr()` is `<coroutine external_future(N)>`,
    not CPython's `<coroutine object sleep at 0x...>`, and awaiting it a second
    time replays the same result where CPython raises
    `RuntimeError: cannot reuse already awaited coroutine`.

`delay` accepts only real numbers, matching CPython's `delay <= 0`: an
`__index__`-able class is rejected here although `time.sleep()` accepts it.
A negative delay waits zero seconds instead of raising, as CPython
effectively does, and one past ~9223372036.85 seconds is clamped to that
maximum rather than raising the `OverflowError` `time.sleep()` raises (see
[time.md](time.md)).
A NaN delay raises CPython's `ValueError: Invalid delay: NaN (not a number)`,
but at the call rather than at the `await`.

## Concurrency model

Concurrency is cooperative and host-driven. `gather` suspends Monty whenever
every branch is blocked on an external call, hands the pending calls to the
host, and resumes when the host returns results. There is no preemption, no
threads and no exposed event loop.

### Siblings left running by a failed `gather` only advance while something else suspends

When one child of a `gather` raises, the siblings keep running as they do in CPython.
They resume only when a host result arrives or when another task awaits: Monty's scheduler runs ready tasks only at
those suspension points and has no idle loop that would otherwise turn.
Code that catches the error and then returns begins root cancel-and-drain shutdown;
siblings may be cancelled before their ordinary body resumes:

```python {test="skip"}
import asyncio


async def tick(): ...  # awaits a host call


async def raises():
    raise ValueError('x')


async def sibling():
    await asyncio.gather(tick())
    print('sibling finished')


async def main():
    try:
        await asyncio.gather(sibling(), raises())
    except ValueError:
        pass


asyncio.run(main())
```

CPython prints `sibling finished` here, Monty prints nothing.

An external call a sibling already passed to the host is still resolved by the host.
Its result reaches the sibling; a result arriving for a `gather` that has already failed is discarded.

After catching the error, the caller can run recovery code.
When the frame that started the `gather` enters a `finally` block or exits a context, Monty cancels and drains its
unfinished coroutine children before running that cleanup.
This also applies when a helper has already returned.
Descendants passed back to the caller normally finish first, but cancellation can interrupt their ordinary waits.
Passing an existing `Task` to `gather` leaves its lifetime with the run or its explicit task group.
[Protected cleanup](#host-cancellation-and-protected-cleanup) waits for its own children.

Which task runs next also differs.
A task resumed by a host result runs to its next suspension before any other ready task gets a turn, where CPython's
loop takes them in the order they were woken.
Among the tasks that do resume, only the ordering differs.
This applies to all async code, not only to siblings of a failed `gather`.

### Calls to async host functions raise at the `await`

With `stream_async_calls` (on by default for remote pools), a `feed_run` call to an `async` host function that is not
awaited at once returns an awaitable without waiting for the host (see [starting calls without waiting](../host-functions.md#starting-calls-without-waiting)).
Whatever the host reports about the call is raised where the awaitable is awaited, including a `TypeError` for
arguments the host function does not accept and a `NameError` for a name the host cannot resolve.
CPython raises both at the call.
An awaitable that is never awaited still runs on the host, where an un-awaited CPython coroutine never runs its body.
The arguments cross to the host at the call, so mutating a mutable argument between the call and the `await` is
invisible to the host function; a CPython coroutine would see the mutation.

### `gather` does not start its children until it is awaited

CPython's `gather` schedules each awaitable as a task straight away, so the children run whether or not the result is
ever awaited.
Monty holds the awaitables and spawns nothing until the `await`, so a `gather(...)` whose result is discarded runs no
code at all:

```python {test="skip"}
import asyncio


async def boom():
    print('boom ran')
    raise ValueError('x')


asyncio.gather(boom())  # CPython prints `boom ran`, Monty runs nothing
```

Awaiting the gather later still runs the children, and a gather that has already failed re-raises its cached
exception on every later await.

Neither does Monty report the exception CPython loses track of here.
CPython prints `_GatheringFuture exception was never retrieved`, a `future:` line and the traceback to stderr when a
gather holding an unretrieved exception is collected.
In Monty that gather never ran, and no sandboxed code can write to stderr in any case — `print()` rejects its `file`
argument.

### Nesting `gather` inside `gather` is bounded by `max_memory`

CPython nests gathers as deeply as memory allows, and the depth costs nothing beyond the futures themselves.
Monty holds a walk frame per level while it commits the nest, so awaiting a deep nest costs memory on top of what the
nest already occupies.
A session with `max_memory` set can therefore build a nest it cannot await: the `await` ends the run with
`MemoryError: memory limit exceeded`, which sandboxed code cannot catch (see [memory limits](../resource-limits.md#memory)).
The nesting is not charged against the recursion limit in either interpreter, and a session with no memory limit has
no bound to hit.

## Public Queue subset

`asyncio.Queue(maxsize=0)` supports `put`, `get`, `task_done`, `join`, `qsize`, `empty`, `full` and read-only `maxsize`.
The constructor accepts signed 64-bit integers and booleans, with a maximum capacity of 4294967295.
Nonpositive sizes are unbounded within session memory limits.
Booleans are reported as integers.
Floats and objects implementing `__index__` are rejected.
The constructor cannot be subclassed or subscripted, and queue type names and error messages can differ from CPython.
`put_nowait`, `get_nowait`, `shutdown`, `QueueEmpty` and `QueueFull` are unavailable.

Even an immediately ready `put`, `get` or `join` lets other tasks run.
Getters and putters each wait in FIFO order, with eligible getters taking priority.
A wake-up reserves a turn, so `qsize()` changes only when the operation resumes and transfers the item.
Cancellation before that point leaves the item with its original owner.
Cancellation after delivery does not undo the transfer.

A queue can be reused after the tasks in a run finish.
A stored `put` or `get` starts in the task that awaits it.
Queue operations never ask the host for a reply, and Monty does not detect deadlocks.
A snapshot taken at a host call can preserve a reservation, but queue operations alone do not suspend the run for
the host.

## Private experimental extensions

The directive and underscore-prefixed APIs below are experimental authoring extensions.
Use the public Task, TaskGroup and Queue subsets for ordinary async code.
These extensions retain separate cancellation and ownership policies.

### Experimental host coroutine dialect

A first module statement `from __monty_host__ import host_coroutines` selects a Monty compiler dialect.
This reserved directive is not an importable Python module, binds no name, and cannot be aliased or placed after another statement (including a docstring).
It applies to that source compilation only; a later REPL or `exec` compilation must select it again.

In this dialect all `async def` functions return lazy generators driven by `next`, `send`, and one-argument `throw`.
`await` delegates to a generator continuation, including another dialect async function.
When driven with `next`, `send`, or `throw`, it does not await native Coroutine, ExternalFuture, GatherFuture, or arbitrary `__await__` objects, and does not select or run sibling tasks.
The ordinary `asyncio` scheduler remains the default without the directive; the two kinds of awaitable are not interchangeable.
`await` outside an async function, in lambdas, or in comprehension bodies is rejected in this dialect.
Async generators, `async for`, and async comprehensions remain unsupported.

`async with` inside dialect async functions accepts simple user-class instances defining class-level `__aenter__` and `__aexit__` methods returning generator continuations (or native awaitables when using the native entry below).
Multiple managers and unpacked targets use the same nesting and binding rules as ordinary `with`.
There are no async contextmanager decorators, inheritance, or general awaitable protocol adapters.
Missing async methods raise `AttributeError`; non-instance context values raise `TypeError`.
When manually driven, invalid await operands (such as `await 3`) and async protocol methods returning non-generators raise `NotImplementedError`, rather than CPython's `TypeError`.
Exit receives the exception type, exception object and `None` rather than a traceback object.
As with [ordinary context managers](with.md), exit is looked up again at exit, so replacing `__aexit__` during the body calls the replacement.

Cancellation and resource/child ownership are host/library policy; the syntax itself injects no cancellation and implements no deadlines or task groups.

### Experimental native entry

Module-level `await` without an active coroutine remains unsupported on this route.
The explicit generator method `_native1()` runs the dialect continuation on the existing native task.
Direct yields and dialect `await` on that route accept native coroutines, external futures, and `asyncio.gather` results.
Generator operands still delegate to their durable continuation; arbitrary `__await__` objects remain unsupported.
`asyncio.gather` accepts dialect generators and ordinary synchronous generators directly, as well as native coroutines, nested gathers and external futures.
Each generator runs through the native continuation bridge: it may return without yielding, delegate to another generator, or yield a native coroutine, external future or gather result.
Arbitrary yielded values and arbitrary `__await__` objects are unsupported; accepting a synchronous generator does not make general Python iteration an asyncio operation.
Passing the same suspended generator object twice (for example, `c = legacy_generator()` followed by `asyncio.gather(c, c)`) raises `ValueError: generator already executing`.
Unlike CPython asyncio, this bridge does not deduplicate repeated awaitables into shared result slots.
Use distinct calls such as `asyncio.gather(*(read_file(path) for path in paths))`.
Ordinary `next`, `send`, and `throw` retain their separate behavior.
Host cancellation also reaches this entry, with the [protected cleanup behavior](#host-cancellation-and-protected-cleanup) above.
On this experimental native route, delivery interrupts an unresolved original or cleanup error with the cancellation signal.
Prospective `except` dispatch outside active cleanup may evaluate its type expression and match that signal.
If matching began before cancellation, its active selector continuation is abandoned when cleanup protection ends and the signal is delivered.
A selector return is not suppression of its caller’s error.
Handlers inside active cleanup retain normal behavior; handlers after cancellation delivery may perform authored recovery.
Required synchronous and async context exit calls finish their suppression bookkeeping before delivery: a false result retains the error, a true result suppresses it, and a raised exit error replaces it.
This bookkeeping guarantee does not provide preemption of blocking synchronous I/O or nonterminating exit code.
This does not implement cancellation counters, uncancel, or automatic exception-group typing.

### Experimental owned children

`asyncio._scope()`, `_spawn(coroutine)`, `_cancel(handle)` and `_drain()` are experimental native-only authoring primitives, not asyncio compatibility APIs.
One scope may be open per Rust task; nested scopes in the same task are rejected.
`_spawn` returns an awaitable child handle; only its owning task and scope can join or cancel it.
An explicit join delivers the result or exception, consuming the scope's error obligation only when the owner resumes.
Unjoined ordinary child errors remain owned until `_drain()` returns them as exception objects, in spawn order.
Sibling failures do not cancel other children.
`_drain()` closes admission, cancels unfinished children, and waits for their cleanup before returning.
An authoring context manager must await this drain in `__aexit__` before resource cleanup.
Cancelling a completed owned handle is a no-op.
Guest child cancellation raises one catchable `asyncio.CancelledError('guest')`; returning after catching it still makes joining raise that cancellation.
An ordinary failure during child cleanup remains visible as an error.
Host cancellation fans out through the owned child tree, including owners parked on child joins.
A cancelled join detaches its waiter without consuming the child outcome; scope exit still drains the child before parent cleanup.
A drain in progress preserves its reply and completes before delivery of a pending cancellation.
Child admission stays closed after host cancellation, including after catching the signal or attempting a new scope.
Gathered descendants remain scope obligations after first-error delivery or after their immediate owner completes.
Scope exit cancels and drains those descendants before parent resource cleanup; first-error delivery alone does not cancel siblings.
Cancellation detaches a gather waiter without consuming an undelivered error, and reaches nested gathered tasks and direct external futures.
Gathered cleanup continuations retain their protected replies across repeated cancellation.
Ordinary gather failures that no waiter receives are retained in `scope.errors` before the explicit-child errors.
Their order follows settlement and lifetime transfer; explicit-child errors retain spawn order.
New gathers are rejected after cancellation except within protected cleanup.
The thin experimental Scope binding supports deferred async cleanup in LIFO order after child drain, retaining ordinary failures in `scope.errors` while attempting the remaining cleanups.

### Experimental bounded queues

The native continuation experiment exposes
`asyncio._queue(capacity)`, `await asyncio._queue_put(queue, value)` and
`await asyncio._queue_get(queue)`. Capacity must be an integer from 1 through 4294967295 on both native and Wasm;
booleans, zero, negative and unbounded capacities are unsupported. Tokens have no public
attributes or methods. Operations are lazy and single-await; wrap an operation
in an ordinary coroutine to use it with `gather`.

Values and waiters are FIFO. Both immediate and blocked operations cooperate
with the scheduler. Cancellation before delivery revokes the reservation,
leaving the retrieved value in the queue and the pending put value outside it. There is no
`join`, `task_done`, `shutdown`, timeout or nonblocking API. A program whose
remaining tasks all wait on queues can deadlock; there is no timer or implicit
producer. Checkpoints are available at external suspension boundaries, not
at every queue await.
