# Snapshot fixtures

Only compatibility with previously written bytes needs a checked-in binary.
Behavioral snapshot tests create current state in memory, serialize it, and independently restore it.

| File                  | Purpose                                                                                    | Origin                                                                          |
| --------------------- | ------------------------------------------------------------------------------------------ | ------------------------------------------------------------------------------- |
| `dump_v37.bin`        | Reject genuine state from before the pre-release compatibility reset.                      | VM API extension work based on `ee3f550d`; `FIXTURE_STATE` in `dump_compat.rs`. |
| `dump_v36.bin`        | Reject the genuine preceding snapshot format, before queue work accounting.                | Dedicated CancelledError change, `1667caad`.                                    |
| `dump_v14.bin`        | Reject a genuine upstream snapshot below the supported minimum.                            | Upstream dataclass change, `9000dc6c`.                                          |
| `anyio_scope_v35.bin` | Reject genuine suspended state retaining the old cancellation signal and an active shield. | AnyIO scope change, `e5077481`.                                                 |

[Dump compatibility tests](../dump_compat.rs) reject all the upstream v14–18 files, including the location,
type, name, iteration and pattern-matching fixtures.
Upstream commit `bf1ff80c` supplied `location_table_v1.bin`.
Commit `e2e5d285` retained the v16 fixture from `534cb25d` as `dump_v16_main.bin` and added `dump_v16.bin`.
The frozen v40 idle session covers legacy location maps.
Commit `4f5393e4` produced `types_v50.bin` with `TYPES_FIXTURE_STATE` and `TYPES_FIXTURE_CALL`.

See [the dump format](../../src/dump_format.rs) for the writer version and minimum supported version.
The suite checks older and future version headers without storing a file for each version.
Never regenerate historical files with the current serializer.

## SHA-256

```text
3ef060e2943c2a4c07bae6f341e165d93663fcd140bd21be569a75d73a047051  anyio_scope_v35.bin
59697b04dd7ac16102938284667d12a3634aa0c35acb0b1297d6beb76f47fd3c  dump_v14.bin
2780f46b7efe38eed8b876e0ac69b22bdb3f1d0897a586857a5e06a4b67bf558  dump_v16.bin
02f21e707f918ee952f50d78cd1c0a206d15a258e2eefcf05eddd1273cf68e9d  dump_v16_main.bin
a8dcfa41497a5ce0bbca125df2997d7b9fc802b51208129a9a7d30b551d8d498  dump_v17.bin
c0623334809e700613b8aca14cc1f2b78f097f8b836ce9ef726ac89133cd9d1a  dump_v18.bin
72af94f9396f082c1bcc85562ca0e50106a68c5594bf9013542ff3ca829b5a08  dump_v36.bin
b4a7d974ae30823d67d47bdcf1c0631c80d684c65b7d05d4d318385b1f02cb39  dump_v37.bin
7d5dc25c349e37ceade570c5955d6cbe6fc1ed98e61d21df46b4ba1085c8b83c  fnmatch_v17.bin
f6d10f701ba78952a7ca0f9318db2911aaded7d7bd0c6095f15fb4b78365ef15  iteration_v16_default.bin
288a7a0d09f0d69683c19656a4e55d9da5944b72d7a402811c85b42230c9a8d5  iteration_v16_loop.bin
261910f1969ddc8bc9bd800e9b934eaf5120ee396e8baf1969c2482af5cb254b  location_table_v1.bin
27e87be4b44c40879255a8ed88806dc9b04edd7d932d7285b06c5be8ffa7db78  names_v15.bin
eba28e2e632d1b8fb51d78c3f8c5eb3ca5de77ff2f2a3df69412243ce817db7a  types_v15.bin
fd9927757ab8f603180e6bf68a28ec322b06ad70a658c79ecc77c49e25b3e5a1  types_v50.bin
```

## Frozen v40 baseline

`baseline_v40/manifest.json` records six immutable snapshots produced by clean commit `71cef5732232d74751c0ef7c826c226f2d53dd5d`.
Its manifest includes source hashes, producer tree/toolchain/build provenance, snapshot hashes, state assertions and continuation expectations.
The native-produced bytes were restored twice on both native and actual Wasm, including partial abandonment and sticky cancellation.
The snapshot files total 117701 bytes.
Do not regenerate these files; use the capture command to create a separate candidate for a later baseline.
Freezing this producer does not itself enable another snapshot format or promise compatibility with upstream snapshots.

To verify these exact bytes against a current consumer build:

```sh
python3 tools/concurrency/run.py verify-baseline \
  --association playground/consumer-build/association.json \
  --manifest crates/monty/tests/fixtures/baseline_v40/manifest.json \
  --output playground/baseline-v40-check-1
```

The [capture sources](concurrency/baseline/) include the idle state shared with `dump_compat.rs`.
See the [runner guide](../../../../tools/concurrency/README.md#candidate-snapshot-baseline) for how to capture a
candidate and record its provenance.
