# Code maintained for compatibility

This file lists code and public names that exist only so that older callers, dumps and clients keep working.
Each one has a `MAINTAIN-UNTIL(<kind> <version>)` comment at its declaration, naming the last version that needs it.
`git grep MAINTAIN-UNTIL` finds them all.
Add an entry and a marker in the PR that adds such code, and delete both in the PR that removes it.

- `MAINTAIN-UNTIL(api 1)`: a deprecated public name, needed while the 1.x API is supported.
- `MAINTAIN-UNTIL(dump 13)`: needed to load dumps of version 13 or lower, so while `MIN_SUPPORTED_DUMP_VERSION`
    (`crates/monty/src/dump_format.rs`) is 13 or lower.
- `MAINTAIN-UNTIL(protocol 8)`: needed to serve clients of protocol version 8 or lower, so while
    `MIN_SUPPORTED_PROTOCOL_VERSION` (`crates/monty-proto/src/lib.rs`) is 8 or lower.

Releases wrote these dump versions and spoke these protocol versions:

| Release                 | Dump version | Protocol version |
| ----------------------- | ------------ | ---------------- |
| 1.0.0 to 1.1.0          | 13           | 5                |
| 1.2.0, 1.3.0            | 13           | 6                |
| 1.4.0                   | 14           | 6                |
| 1.5.0                   | 15           | 7                |
| 1.6.0                   | 15           | 8                |
| 1.7.0-beta.1            | 16           | 9                |
| 1.7.0                   | 17           | 9                |
| 1.8.0-beta.1 to -beta.4 | 18           | 9                |

## `api`

- `api 1`, Python: `AsyncMontyWebsocket`, the `connect_headers` argument, the `session_id` property, and
    `AbstractOS.dispatch` overrides without the `is_async` keyword.
- `api 1`, JavaScript: `MontyWebsocket`, `MontyWebsocketOptions`, `WebsocketCheckoutOptions`, the `connectHeaders`
    option, the `sessionId` getter, and `ResourceLimits.maxDurationSecs`.
- `api 1`, Rust: the `telemetry-adapter` feature and `telemetry_adapter` re-export of `monty-pool`.
- `api 1`, all remote clients: `ws://` and `wss://` URLs, accepted by `dial_url`.

## `dump`

- `dump 13`: the dataclasses upgrade (`modules/dataclasses/legacy.rs`), `DumpedCursor`, and defaults for the fields
    added by host imports, frozen functions and `open()`'s `newline`.
    `HeapFields.decimal_contexts` belongs here but has no marker, because files under `heap/` need approval to edit.
- `dump 14`: `rebase_legacy_eval_offsets`, `DumpedImportArgs`, `VM::suspended_import`, and defaults for the fields added
    by file imports, `future_annotations`, `execution_clock` and exception chains.
- `dump 15`: `DumpedBuiltins`, `DumpedExtFunction`, the per-entry location map decoder, and defaults for class bases
    and positional writes.
- `dump 16`: `BuiltinsFunctions::Filter` and `Map`, `PostConversionEffect::BufferLoad`, the `default` field of
    `FileNext`, and defaults for task names and sleeps.
- `dump 17`: the native `fnmatch` module, `VM::assert_legacy`, `dump_upgrade/names.rs`, the one-argument
    `validate_iterator`, `AttributeResolution::DefaultModule`, and defaults for frame results, descriptor flags and
    generators.
- `dump 18`: `Opcode::CallAttrKw` and `Opcode::CallAttrExtended`.

## `protocol`

- `protocol 8`: `legacy_binary_writes`, which the worker sets for clients that cannot service positional binary writes,
    with `MontyRepl::set_legacy_binary_writes` and `ReplProgress::set_legacy_binary_writes`.
