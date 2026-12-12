# monty-proto

The wire protocol connecting [Monty](https://github.com/pydantic/monty) worker
processes to the clients that drive them.

Monty executes untrusted Python, and a Monty process can never be made fully
crash-proof against memory errors (stack overflow aborts, allocator aborts —
the [`monty-alloc`](https://crates.io/crates/monty-alloc) allocator turns the
latter into this crate's `OOM_EXIT_CODE` so a client can classify them).
The subprocess architecture isolates those crashes: a client — the
[`monty-pool`](https://crates.io/crates/monty-pool) crate, and through it the
Python and JavaScript packages — drives `monty subprocess` workers over
framed stdio (or a gRPC stream), and a dead worker is simply replaced. This crate
defines the protocol both sides speak.

The protocol is protobuf (rather than Monty's internal CBOR dump format) so a
client or worker can be implemented in any language — see
[`proto/monty/v1/monty.proto`](https://github.com/pydantic/monty/blob/main/crates/monty-proto/proto/monty/v1/monty.proto)
for the schema and the protocol rules documented alongside it.

## What the crate provides

- `pb` — prost-generated message types. The generated code is checked in;
  regenerate with `make generate-proto` (CI enforces sync via
  `make check-proto`).
- `FrameReader` / `write_frame` — 4-byte little-endian length-prefixed
  framing, with a hard cap on frame length.
- Fallible conversions between `pb` types and Monty's public types
  (`MontyObject`/`CallArgs`/`NamedValues` over a `MontyGraph`,
  `MontyException`, mounts, resource limits, ...).
- Host-object routing on the wire: host-backed `ClassInstance` / `ClassType`
  nodes carry host-generated uuids, and `FunctionCall.object_id` /
  `NameLookup.object_id` route their method calls and lazy attribute lookups
  back to the client's per-session instance store; sandbox-defined classes and
  instances carry worker-generated uuids that never reach that store. Calling a
  host-backed instance arrives as a `__call__` method call on its uuid.
- Host modules: `OsCall.import` requests a missing top-level module; answer with its value or `not_found`.
  Dotted imports read further components as attributes of that value.
  Before type checking, `import_stubs` requests host stubs once per module per session.
  Answer with a dict of dotted module paths to `.pyi` source or `None` for host modules without stubs.
  Omit names the host does not serve.
  A client setting `Feed.resolve_type_check_imports` may also receive `ImportStubs.file` with one module name and search path.
  It uses the same `IMPORT_STUBS_CALL_ID`: answer with `module_file` (`.pyi` preferred to `.py`) or `not_found`.
  `validate_import_stubs_answer` checks host declaration replies without copying sources.
  `import_stubs_from_answer` applies the same checks before constructing owned `ModuleStub`s.
  Both enforce the [import-stub storage budget](https://pydantic.dev/docs/monty/concepts/resource-limits/#import-stubs).
- Type hints: `OsCall.get_type_hints` asks for the hints of a host function (by name) or host class
  (by `ClassType` id) when sandbox code calls `typing.get_type_hints()` on it.
  Answer with a dict of hints; `not_handled` means `{}`.
- `PROTOCOL_VERSION` / `MIN_SUPPORTED_PROTOCOL_VERSION` — the wire schema
  version a client declares in `Configure`, and the range a worker serves.
  Versioned independently of the monty package: peers on different releases
  interoperate as long as their protocol versions overlap. There is no in-band
  negotiation, so a worker rejecting a version reports its range in the
  `FatalError` for the client to downgrade to, then exits non-zero.
  Version `0` is always rejected; `monty_version` is diagnostic metadata, not a compatibility check.
  `ResumeFutures.native_cancel` retains cancellation presence, including an empty reason.
  Current Rust callers use `PROTOCOL_VERSION`; cancellation-aware callers must not downgrade.
  Version 11 incorporates upstream gRPC liveness, module-file replies and execution-clock negotiation; pre-merge peers are rejected.
  Snapshot compatibility is checked separately using the dump-format version.
  WIT components require matching bindings separately; their internal Configure
  conversion uses the current version and does not negotiate protobuf capabilities.
  `OsCall.create_exclusive` (field 35) returns a file-handle value.
  A host must reject an unsupported operation rather than fall back to ordinary, potentially truncating `open`.
- `grpc` (cargo feature, off by default) — the `grpc` module: the remote
  transport's vocabulary. `SESSION_PATH` names the `MontySession.Session`
  bidirectional stream, `BytesCodec` moves each message as opaque bytes so both
  ends decode with the frame helpers above, and `Cause` is the `monty-cause`
  trailer a server attaches to the status it ends or refuses a stream with.
  Pulls in `tonic`'s core only (no transport); `monty-pool` enables it.
- `python` (cargo feature, off by default) — the `python` module: PyO3-based
  conversions between live Python objects and `MontyObject`/`MontyException`,
  used by the `pydantic-monty-client` extension module and by the embedded-CPython worker `monty-cpython`
  (in the private `monty-private` repository). The feature pulls in `pyo3` (but never its
  `extension-module` feature — how libpython is linked stays the top crate's
  decision), so pure-Rust consumers pay nothing for it.

Repeated fields and byte buffers in protocol messages use `BudgetVec<T>`.
Construct them from standard vectors with `.into()` or collect an iterator directly; use `.into_inner()` to recover a standard vector without copying.
Host construction and cloning are unbudgeted; fallible `try_push` charges any growth to the active decode budget.

## Positional writes and protocol compatibility

Protocol 9 adds `OsCall.write_bytes_at` for positional binary file-object writes, including ordinary `wb` files.
`Path.write_bytes()` still uses the truncating `OsCall.write_bytes` operation.
Protocol 7 and 8 clients remain supported: sequential `wb` writes use the original write/append calls.
Binary update mode and writes away from EOF raise `NotImplementedError` before issuing filesystem calls to those clients.
The configured client's capabilities also apply after loading a snapshot.
A snapshot suspended on an unsupported operation is refused.
Upgrade relays and filesystem handlers before enabling protocol 9 workers; the client/worker version check does not negotiate
capabilities with an intermediary relay.
Custom handlers serving protocol 9 must implement positional writes rather than substituting append or truncating writes.
The built-in mounts and Python `OSAccess` implement it.

## Values are special-cased for performance

Values cross as one flat `monty.v1.Arena` per message: a post-order node arena in which containers hold child indexes.
A sub-object shared inside the sandbox, or between two arguments of one call, is sent once, and the carrying message
names its roots by index.
prost `extern_path` maps the message onto `WireArena`, a hand-written `prost::Message` implementation that encodes
borrowed `monty_types::unstable::MontyNode`s without cloning and decodes one generated protobuf node at a time.
Each node is validated and converted before being retained in the domain arena; temporary payloads and conversion allocations share the frame budget.
Strings, bytes and reference buffers transfer without copying; reference containers use `WireIndexes`, `WireNodePairs` and `WireNamedTuple` rather than temporary vectors of protobuf ids.
Duplicate fields follow protobuf merging rules, and value depth does not increase decoding recursion.
`tests/differential.rs` proves it byte-compatible against a fully prost-generated oracle (`tests/oracle/`, regenerated
and CI-checked together with the main codegen).

## Workers are untrusted

A client must treat every frame from a (possibly compromised) worker as
untrusted input: conversions from proto to Rust are fallible by design,
decoding enforces a per-frame decode budget and validates every arena index,
and nothing in this crate panics on malformed wire data.

Decode protocol types through `decode_frame` or `FrameReader::read`.
These functions manage the per-frame allocation budget automatically.
`decode_frame_with_budget` lets a host choose a smaller per-frame ceiling.
Direct `Message::decode` calls on these types fail if they allocate payload storage without a frame budget.

Frames are capped at 256 MiB, with a separate default 1 GiB budget for cumulative decoded allocation requests.
Hosts can lower the allocation budget; values above 1 GiB are clamped to that ceiling.
This budget is independent of the session's `max_memory`.
Compact messages can require much more memory when decoded.
The budget covers arena slots, repeated-field capacity, strings, byte buffers, boxed payloads and BigInt storage.
Temporary protobuf buffers and conversions into domain nodes share this budget.
Child references include an allowance for host container storage; shared sub-objects are encoded once.
Growth charges the full replacement allocation, with no refunds for discarded payloads.
A frame can therefore exceed the budget even if its final decoded value occupies less than 1 GiB.
The receiver checks the budget before allocating payload storage.

The wire buffer, bounded stack and error storage, allocator metadata and subsequent host conversions are not counted.
Each concurrent decode has its own budget; this is not a process-memory limit.
See `DEFAULT_MAX_DECODE_BYTES` in `src/frame.rs` for the accounting contract.
The browser component uses separate decoded-value estimates for WIT arenas, with the same 1 GiB ceiling.
Those checks do not account for all allocations made by the component ABI or JavaScript conversion.

Invalid dates, timedeltas and other semantic values are rejected after parsing each protobuf node.
An exception name the receiver does not know decodes as `Exception`, with the name leading its message
(`statistics.StatisticsError: ...`), so a peer from a newer release can add exception types without ending the session.
The browser component validates semantic values while converting WIT arenas.
A client receiving an invalid frame discards the worker with a protocol error.
A worker receiving such a malformed request reports `RuntimeError("protocol violation: malformed request: ...")`
and keeps the session.

## Worker state machine

The `worker` cargo feature (off by default) adds the `worker` module: the
transport-agnostic worker state machine, shared by the native `monty subprocess`
worker and the wasm worker. It links the `monty` interpreter, so only
worker-side crates enable it.

Error and typing-error replies carry optional `WorkerEvent.feed_suspended` state from the worker.
It distinguishes a rejected request that preserves a suspension from an execution error that ends the feed.
Older workers and errors generated by a transport omit it. A client must preserve an outstanding suspension when this state is unknown.
This additive field does not change the protocol version or snapshot format.

Trace context crosses per message, as W3C `traceparent` values.
`ClientRequest.traceparent` names the caller's span on a `Feed` or `Load`, including one a `Configure` carries.
`WorkerEvent.traceparent` names the sender's span on `FunctionCall`, `OsCall`, `NameLookup` and `ResolveFutures`;
`FunctionCall.traceparent` does so for each call in a `StreamedCalls` event.
A server that records spans sets the event fields, and may parent its own spans to the request's.
The `monty` worker records no spans: it never sets the event fields and ignores the request's.
The fields are advisory: execution does not depend on them, and `Traceparent::parse` and the `parsed_traceparent`
accessors read anything but a well-formed version-`00` value as absent.
`TracedRequest` and `OpeningRequest::with_traceparent` encode a borrowed request under another `traceparent`.
These additive fields do not change the protocol version: a peer that does not know them skips them.

An external `FunctionCall` with `allow_eager_await = true` permits the client to await a coroutine before replying.
The client sends its value or exception in `ResumeFutures`, with exactly one result matching the call ID.
The worker creates a settled awaitable and continues, avoiding a separate `ResolveFutures` suspension.
Synchronous returns still use `ResumeCall`; clients may also ignore the hint and register a pending future as before.
Older workers omit the flag, which defaults to false, so newer clients retain the existing reply sequence.

Calls to async host functions start without suspending when the client sets `Configure.accepts_streamed_calls` and the feed
sets `Feed.stream_async_calls`; a client answering every call itself, as `feed_start` does, leaves the feed's flag unset.
A call is eligible when its callee's `Function` value has `is_async` set, or when the call has no receiver and the
feed lists its name in `Feed.async_functions` (the case of a bare name the client never supplied a value for).
A call the sandbox awaits at once with no other task to run still suspends, so the client can answer it eagerly.
The worker registers the call's future itself, sends the call in a `StreamedCalls` event and keeps running.
`StreamedCalls`, like `Print`, does not end the turn, and every started call is sent before the turn-ending event that
follows it, so a `ResolveFutures` only names calls the client has received.
The client settles them through the usual `ResolveFutures` / `ResumeFutures` exchange.
Without the flag the worker suspends with `FunctionCall` as before, which keeps an older client, or a relay forwarding
for one, from seeing an event tag it does not know.
Older workers ignore the flag, so it needs no protocol version change; a relay that cannot forward `StreamedCalls`
must clear it.

## Monty crates

- [`monty`](https://crates.io/crates/monty) — the core interpreter: Python parser, bytecode VM, and sandbox.
- [`monty-types`](https://crates.io/crates/monty-types) — the shared boundary data types (values, exceptions, OS calls, resource limits) hosts use without linking the interpreter.
- [`monty-fs`](https://crates.io/crates/monty-fs) — host-side filesystem mounts: maps virtual sandbox paths to real host directories.
- [`monty-runtime`](https://crates.io/crates/monty-runtime) — the `monty` binary: REPL, file runner, and subprocess worker mode.
- [`monty-pool`](https://crates.io/crates/monty-pool) — an elastic pool of crash-isolated `monty` worker subprocesses.
- [`monty-proto`](https://crates.io/crates/monty-proto) — the protobuf wire protocol spoken between clients and workers. **this crate**
- [`monty-type-checking`](https://crates.io/crates/monty-type-checking) — type checking of sandboxed code, powered by [ty](https://docs.astral.sh/ty/).
- [`monty-typeshed`](https://crates.io/crates/monty-typeshed) — the trimmed typeshed stubs describing the stdlib subset Monty implements.
- [`monty-macros`](https://crates.io/crates/monty-macros) — the proc macros behind `monty`'s argument parsing.

The optional experimental `ResumeFutures.native_cancel` string requests native single-task cancellation before processing the same batch's results.
Absent preserves ordinary semantics; empty is a present first cause.
It is accepted only at ResolveFutures for a single native main task directly blocked on one external future.
The WIT `futures-request.native-cancel` field carries the same input.
