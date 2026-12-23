# CPython stdlib tests

`make test-cpython` type-checks the suites enabled in [`vendor.toml`](../../../monty/stdlib/vendor.toml) and runs them on Monty and CPython.
It fetches the pinned CPython archive into `work/cache/` on the first run and verifies its SHA-256 before each extraction.
It extracts `Lib/test`, the license, and the listed support files into `work/generated/` and applies the test patches.
Both directories are gitignored.
`make test-cases` does not need these files.

Use the CPython release in [`.python-version`](../../../../.python-version) for both test commands.
Set `PYO3_PYTHON` to that interpreter's executable if your shell uses a different Python.

To run a single suite, run `make prepare-cpython-tests` first, then build the worker and run the test:

```sh
cargo --config profile.dev.package.monty.opt-level=1 build -p monty-runtime
cargo --config profile.dev.package.monty.opt-level=1 run -p monty-datatest --features cpython-tests -- test_keyword.py --nocapture
```

## Discovery and exclusions

CPython discovers and runs the suite with its own `unittest` and resolves `test.support` and fixtures from the prepared tree.
Monty uses that discovery to select methods, then imports the suite and the patched [`unittest` package](patches/0003-unittest-package.patch) from a read-only mount of `work/generated/Lib`.
Monty runs the methods in ordinary workers with a 256 MiB memory limit per session.
The cap matches wheel training; the CPython reference run does not use it.
Calls outside the test mount use the worker's default OS behavior, not the mock OS used by Monty's own fixture tests.
The patched [`test.support` package](patches/0016-test-support.patch) loads portable helpers such as `NEVER_EQ` on
both interpreters, but does not initialize CPython-only helpers on Monty.
Neither package is bundled with the runtime.
It creates a new instance per method, runs `setUp` and `tearDown`, and drains the cleanup stack in LIFO order even after an error.
The runner raises the first failure and reports any later teardown or cleanup failures on stderr.
The Monty runner stops on the first failing method or subtest.
It skips classes and methods marked by `unittest.skip`, `skipIf` and `skipUnless`, as `TestCase.run` does.
Monty functions take no attributes, so on Monty `skip()` replaces a skipped method with a callable marker.
The runner does not implement class or module fixtures, `skipTest()`, or expected failures.

[`skips.toml`](skips.toml) affects Monty only.
Under `[suites."<file>".exclude]`, list exact `unittest` IDs with reasons.
Patch import-time blockers so every enabled suite loads and runs at least one method on Monty.
Stale IDs and enabled suites with no runnable methods are errors.
Set `isolated = true` under a suite's table when methods need separate Monty sessions, such as for an empty module cache.
Use `--nocapture` to see manifest exclusions and skipped tests on both interpreters.

## Type checking

Each suite's type check runs separately from its runtime tests and fails on any diagnostic, including unused ignores.
It checks the prepared suite source, including methods excluded from runtime by `skips.toml`, using Monty's normal stdlib stubs.
For a suite enabled only as a slice, methods outside that slice are not checked.
File imports resolve from the same read-only `Lib` mount used at runtime.
The checker reads the patched `unittest` source, which declares `main()` under `TYPE_CHECKING` so the suites' guarded entry points can stay unchanged without exposing a runner in Monty.
The JSON suites use a [test-only `test.test_json` stub](test_json.pyi) for their helper classes.
Use rule-specific `# ty: ignore[...]` comments for deliberate runtime probes outside the stubs or for missing APIs in excluded methods.
Keep those comments in a separate patch, and remove them when the relevant stub changes make them unnecessary.

## Adding a suite

Add the suite path relative to `Lib/test` to `[tests].suites` in `vendor.toml`.
List any additional files outside `Lib/test`, or helper files that need patches, in `[tests].support` relative to `Lib`.
Use `[tests.slices.<file>]` for an intentionally partial suite: list the selected methods by class, with an empty list for helper base classes.
The preparation step retains the selected methods verbatim and applies patches to that slice.
List namespace-package fixture directories under `[tests].fixture_packages` to give them empty `__init__.py` files.
Run `make prepare-cpython-tests`, then edit the generated files and save the changes with `scripts/vendor_stdlib.py --test --make-patch … --reason '…'`.
Preparing the tree again overwrites local edits, so save the patch first.
Keep upstream imports, inputs, and assertions where possible.
The harness imports the suite as a module, so a guarded `unittest.main()` does not run.
If a missing import is only needed by excluded methods, move it into those methods so the rest of the suite can still load.
