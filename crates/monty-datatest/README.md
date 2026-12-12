# Monty fixture tests

Run `make test-cases` with the CPython version pinned in `.python-version`.
To run the bytearray fixtures on both interpreters, use `cargo run -p monty-datatest -- bytearray`.

The `bytearray__xfail_*.py` fixtures record known limitations.
They must pass on CPython and fail on Monty. Remove the marker when implementing the behavior.
