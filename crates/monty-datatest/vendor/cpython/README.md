# CPython stdlib tests

`make test-cpython` type-checks the suites enabled in [`vendor.toml`](../../../monty/stdlib/vendor.toml) and runs them on Monty and CPython.
It fetches the pinned CPython archive into `work/cache/` on the first run and verifies its SHA-256 before each extraction.
It extracts `Lib/test`, the license, and the listed support files into `work/generated/` and applies the test patches.
Both directories are gitignored.
`make test-cases` does not need these files.

Use the CPython release in [`.python-version`](../../../../.python-version) for both test commands.
Set `PYO3_PYTHON` to that interpreter's executable if your shell uses a different Python.

To run a single suite, run `make prepare-cpython-tests` first, then use:

```sh
cargo run -p monty-datatest --features cpython-tests -- test_keyword.py --nocapture
```

## Discovery and exclusions

CPython discovers and runs the suite with its own `unittest` and resolves `test.support` and fixtures from the prepared tree.
Monty uses that discovery to select methods, then imports the suite and the patched [`unittest` package](patches/0003-unittest-package.patch) from a read-only mount of `work/generated/Lib`.
The patched [`test.support` package](patches/0016-test-support.patch) loads portable helpers such as `NEVER_EQ` on
both interpreters, but does not initialize CPython-only helpers on Monty.
Neither package is bundled with the runtime.
Monty runs the selected methods through CPython's `BaseTestSuite`, `TestCase.run()` and `TestResult`.
Fail-fast stops the suite after the first failing case or subtest, once that case's teardown and cleanups finish.
The report includes the test or subtest ID and exception type and message for each failure, including failures during teardown or cleanup.
The result has no Python traceback objects or output buffering.
Decorated skips, `self.skipTest()` and expected failures are reported through `TestResult`.
Monty functions take no attributes, so the decorators wrap methods rather than assigning metadata to functions.
The harness does not run class or module fixtures, and `SkipTest` is not an exception class on Monty.

[`skips.toml`](skips.toml) affects Monty only.
Under `[suites."<file>".exclude]`, list exact `unittest` IDs with reasons.
Patch import-time blockers so every enabled suite loads and runs at least one method on Monty.
Stale IDs and enabled suites with no runnable methods are errors.
Use `--nocapture` to see manifest exclusions and skipped tests on both interpreters.

## Type checking

Each suite's type check runs separately from its runtime tests and fails on any diagnostic, including unused ignores.
It checks the full suite source, including methods excluded from runtime, using Monty's normal stdlib stubs and resolving file imports from the same read-only `Lib` mount used at runtime.
The checker reads the patched `unittest` source, which declares `main()` under `TYPE_CHECKING` so the suites' guarded entry points can stay unchanged without exposing a runner in Monty.
The JSON suites use a [test-only `test.test_json` stub](test_json.pyi) for their helper classes.
Use rule-specific `# ty: ignore[...]` comments for deliberate runtime probes outside the stubs or for missing APIs in excluded methods.
Keep those comments in a separate patch, and remove them when the relevant stub changes make them unnecessary.

## Adding a suite

Add the suite path relative to `Lib/test` to `[tests].suites` in `vendor.toml`.
List any additional files outside `Lib/test`, or helper files that need patches, in `[tests].support` relative to `Lib`.
Run `make prepare-cpython-tests`, then edit the generated files and save the changes with `scripts/vendor_stdlib.py --test --make-patch … --reason '…'`.
Preparing the tree again overwrites local edits, so save the patch first.
Keep upstream imports, inputs, and assertions where possible.
The harness imports the suite as a module, so a guarded `unittest.main()` does not run.
If a missing import is only needed by excluded methods, move it into those methods so the rest of the suite can still load.
