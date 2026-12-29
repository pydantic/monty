---
description: "Where print() output goes in the Monty sandbox: the host callback that receives it, the supported arguments, chunk boundaries and output size caps."
---

# `print()`

Output to `sys.stdout` or `sys.stderr` goes to the host via a print callback (`vm.print_writer`). The
host decides where it ends up; there is no real `sys.stdout` or `sys.stderr`
underneath (see [sys.md](sys.md)).
Output to an `io.StringIO` stays in the stream.

## Supported keyword arguments

- `sep=...` — separator between arguments. `None` falls back to a single
    space. Must be a `str` or `None`; otherwise `TypeError`.
- `end=...` — appended after the last argument. `None` falls back to `"\n"`.
    Must be a `str` or `None`; otherwise `TypeError`.

## Rejected / ignored

- `file=...` — only `None` (stdout), `sys.stdout`, `sys.stderr` and an `io.StringIO` or `io.BytesIO` are accepted.
    `sys.stdout` and `sys.stderr` are opaque markers matched by identity (see [sys.md](sys.md)).
    A `BytesIO` raises CPython's `TypeError: a bytes-like object is required, not 'str'` from its `write()`.
    Anything else raises
    `TypeError: "print() 'file' argument must be sys.stdout, sys.stderr, io.StringIO or io.BytesIO, not {type}"`,
    including an `open()` file and an object defining `write()`, both of which CPython would write to.
    CPython instead raises `AttributeError: '{type}' object has no attribute 'write'`
    for an object without one.
- `flush=...` — accepted and ignored. Output is delivered to the host through
    the subprocess protocol on its own schedule (see "Chunk boundaries" below);
    a `print()` cannot make it arrive sooner.
- Any other keyword raises `TypeError: ... unexpected keyword argument`.

## Behaviour

- Each positional argument is converted via `py_str` (equivalent to `str(x)`)
    before being written.
- The host callback receives formatted chunks. There is no atomicity guarantee
    across multiple `print()` calls if the host interleaves with other output.
- Stderr output is delivered through the same callback with `stream='stderr'`.
    `CollectString` keeps no labels and interleaves both streams in one buffer;
    `CollectStreams` labels each entry.

## Chunk boundaries

Chunk boundaries carry no meaning.
Streaming workers send output when the buffer reaches roughly 8 KiB or its oldest byte has waited out the flush interval (5 ms by default).

- One `print()` can arrive in several callbacks, and several `print()` calls
    can arrive in one. A chunk does not correspond to a call, a line, or an
    argument.
- On a streaming worker, output can arrive without another `print()` call, but a long operation such as a sort
    can delay it beyond the flush interval.
    Set the interval to `0` to receive each completed line as it is written.
- A chunk never mixes stdout and stderr.
- Ordering is exact, between the streams as well, and the buffer is always
    drained before a host call or the end of a run, so output cannot arrive
    after the event it preceded.
- Buffered output is lost if the worker dies *hard*: the pool killing it on
    `request_timeout`, the allocator ending the process at its hard memory
    ceiling, or a crash. A graceful turn drains first, so this only affects a
    worker that never finished — but the window is up to 8 KiB or one flush
    interval of already-complete lines, where line buffering would have sent
    them. A host that would rather have that output than the batching (to see
    what a snippet printed before it hung, say) can set the interval to 0.

Hosts can set the interval per session: `print_flush_interval` (seconds) in
`pydantic_monty`, `printFlushInterval` (seconds) in `@pydantic/monty`, and
`ReplConfig::print_flush_interval` in Rust. `0` turns the timer off and
restores line buffering, one callback per completed line. The wire carries
whole milliseconds, so a positive interval under 1 ms is sent as 1 ms rather
than rounding down into that sentinel, and a negative or non-finite value is
rejected at checkout.

The wasm worker takes the same setting, but it does not stream: a turn's
frames all reach the host together when the turn ends, whatever the interval.
What the setting still decides there is how that output is *split* — one print
callback per frame, and a collector charges its cap per frame — so a snippet
that hangs or is killed yields nothing either way.

## Callback failures

In the Python and JavaScript pool APIs, a print callback that raises aborts the feed after the current protocol turn,
not at the offending `print()`.
Sandboxed code cannot catch the callback's exception.
If the turn suspended, both bindings discard the session; later feeds on it fail.
Check out a fresh session before running more code.

## CollectString / CollectStreams caps

`CollectString` and `CollectStreams` (Rust `PrintWriter` variants and the
matching `pydantic_monty` collectors) accumulate print output in **host-side**
buffers. That growth is **not** covered by `ResourceLimits.max_memory`
(in the pool, that limit applies only to the worker).

- Default cap: **10 MiB** (`DEFAULT_MAX_PRINT_COLLECT_BYTES`).
- Exceeding the cap fails with `memory limit exceeded: {used} bytes > {limit} bytes`.
    - **In-process Rust**: sandboxed code can catch the `MemoryError`.
    - **Pool hosts** (`pydantic_monty`, `@pydantic/monty`): sandboxed code cannot catch the error.
        The host sees `MontyRuntimeError` with an inner `MemoryError` (`exc.exception()` in Python,
        `err.exception.typeName` in JS).
- Pass `max_bytes=None` to disable the cap (trusted hosts only).
- `CollectStreams` charges **64 bytes** per retained entry in addition to the text.
    Rust `PrintWriter::CollectStreams` merges consecutive same-stream fragments.
- Entries follow the chunk boundaries above, not `print()` calls: several
    prints usually collect into one entry. Set `print_flush_interval=0` to get
    one entry per completed line.
- JS (`@pydantic/monty`): `CollectString` / `CollectStreams` accept `maxBytes`
    (camelCase), same 10 MiB default and message; `CollectStreams` charges the
    same **64-byte** per-entry overhead and does **not** merge consecutive
    same-stream fragments (unlike Rust in-process
    `PrintWriter::CollectStreams`), so it charges one per fragment. Output entries are `{ stream, text }` objects
    rather than Python tuples. The cap is a **logical UTF-8 charge**, not a hard
    V8/host-RSS bound: JS stores strings as UTF-16, so host RSS can exceed the
    stated cap.
