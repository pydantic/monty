# monty-pgo

Trains the instrumented worker that Maturin installs during a PGO build.
It runs Monty's test-case corpus through subprocess pool sessions, including type checking.
It also runs the Monty-enabled subset of CPython's `PGO_TESTS` from the pinned test archive, with datatest's exclusions.
The Python interpreter Maturin provides discovers those tests; the instrumented Monty worker runs them with a read-only `Lib` mount.
Each checkout has a 256 MiB memory budget, and workers shut down cleanly to flush their profile data.

Keeping the driver separate from `monty-datatest` avoids compiling the interpreter and CPython bindings into the training build.
The `pgo-training` Cargo profile disables optimisation, debug information and incremental compilation for the driver;
the worker retains its release and PGO settings.

Run `make dev-py-pgo` for a local PGO build.
The runtime's `pyproject.toml` configures Maturin to invoke this driver with the instrumented worker on `PATH`.
