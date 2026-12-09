# Upstream Pydantic tests

Run `make test-pydantic` to run the [296 pinned cases](nodeids.txt) on stock Pydantic **2.14.4** and on the checkout's
[native 2.14 subset](../../../../docs/limitations/pydantic.md).
The 14 `test_type_adapter.py` cases cover container and union validation, repr, JSON inputs and validation errors.
The 44 `test_datetime.py` cases use the upstream `timedelta_ta` module fixture: seven Python `timedelta` inputs,
33 duration conversions and four overflow regressions checking both `validate_python` and `validate_json`.
Another 234 cases from `tests/types/test_*.py` check scalar and temporal conversions, JSON, strict validation,
container inputs and indexed errors.
Two `tests/types/unions/test_union.py` cases check unions of containers; two `tests/test_errors.py` rows check
whether a `ValidationError` message includes the input.
Both interpreters use the upstream assertions and expected error messages.
The [public API test triage](TRIAGE.md) identifies the next cohorts, their blockers, and which cases have passed outside CI.

## Collection and execution

1. `make prepare-pydantic-tests` verifies the archives pinned in [`vendor.toml`](vendor.toml) and prepares the pristine
    reference and patched sandbox trees. Preparation never imports them.
1. Stock pytest 9.0.3 runs the named items from `work/reference` on CPython in an isolated uv environment.
    This step executes **trusted release tests on the host**. It disables plugin autoload and `conftest.py` discovery;
    the datetime test explicitly imports `Err` from `.conftest` and imports `dirty_equals` at module scope.
    `run_reference.py` records the selected factory names, signatures, scopes, generator flags, parameter ordering
    and node IDs under `work/collection`. It does not export Python values.
1. Cargo runs the checkout's worker with `work/site` and `work/collection` mounted read-only.
    The generated `suite_modules.py` imports every `test_*.py` file staged from the release, independently of `nodeids.txt`.
    Monty expands their test and fixture parameter rows and checks the **complete** ID set against stock collection before using its execution order. Test arguments and fixture values are constructed
    in the worker. No Pydantic implementation, host callback or writable mount is provided.

## What fixture support means here

The sandbox uses pytest's `FixtureRequest`, `FixtureDef.execute`/`finish`, yield handling and `SetupState` stack.
It supports synchronous module-local fixtures with function or module scope, aliases, dependencies, autouse,
`request.addfinalizer`, `request.param`, and return or single-yield factories.
Fixture parameters need explicit string `ids`; one direct `parametrize` mark can be combined with them.
`request.getfixturevalue` can resolve names in the item's collected fixture closure.

A separate [lifecycle check](fixture_lifecycle.py) runs the same factories on both interpreters, including deliberate
setup, body and teardown failures. It compares their phase, exception type, message and the full setup/teardown trace.
The check exercises reuse and invalidation of a module fixture depending on a parametrized module fixture, and LIFO
cleanup of a function fixture. Its cases are not counted as Pydantic passes.

### Removing the patches

- [Fixture execution](patches/pytest/0004-sandbox-fixture-execution.patch): replace the exported signatures with
    `FixtureManager.parsefactories()` and `getfixtureinfo()` once Monty supports module enumeration, `inspect` signatures
    and generator detection. Restore wrapping and source diagnostics with `functools.update_wrapper` and traceback
    support. Use real `CallSpec2` and `IdMaker` before enabling indirect/stacked marks, arbitrary fixture IDs, or fixtures
    that depend on a direct test parameter. Conftest/plugin fixtures, overrides, other scopes and async fixtures are
    outside this runner.

- [Scope stack](patches/pytest/0005-fixture-scope-stack.patch): replace `fixture_items.py`'s two node types with the
    pytest collector tree and run setup/post-finalizer hooks through pluggy. Restore traceback replay and grouped
    teardown errors when Monty supports `with_traceback` and `BaseExceptionGroup`; multiple teardown exceptions are
    currently reported in one `RuntimeError` message.

- [Duration cohort](patches/pydantic-tests/0004-duration-fixture-cohort.patch): restore more of `test_datetime.py`
    as model and constrained datetime types become available. Keep its actual fixture and consumers together.
    Remove the explicit row IDs and module test-name snapshot when the sandbox can collect the pristine module.

- The [scalar](patches/pydantic-tests/0005-scalar-type-tests.patch), [temporal](patches/pydantic-tests/0006-temporal-type-tests.patch),
    [container](patches/pydantic-tests/0007-container-type-tests.patch) and [union and error](patches/pydantic-tests/0009-union-and-validation-errors.patch)
    patches retain individual rows when only part of a function works.
    Among the omitted inputs are `bytearray`, `dict_keys` and `dict_values` as sequence inputs, generator rows with
    per-case marks, and unordered results checked with `dirty_equals.IsOneOf`.
    [Row IDs and module exports](patches/pydantic-tests/0008-collection-ids-for-types.patch) can be removed once the sandbox collects the pristine type modules.

## Extending the suite

1. For a new module, add its path and any missing package `__init__.py` to `vendor.toml` and prepare the tree.
    Edit `work/site/tests` to restore the upstream function or row.
    Give parameter rows explicit IDs matching stock pytest on the pristine file. Add the full IDs to `nodeids.txt`.

1. Save the changes **before preparing again**:

    ```sh
    uv run --no-project scripts/vendor_pytest.py --offline --project pydantic-tests \
        --make-patch 0010-restore-cases --reason 'Name the restored cases and the API they now use.'
    ```

1. Run `make test-pydantic`. Missing, duplicate, skipped or failing reference cases cannot count as passes.
    `scripts/vendor_pytest.py --offline --check` checks both source trees for drift; it does not run tests or collect
    metadata. Remove a compatibility patch only if the intended cases still run.
