"""Run the retained fixture-free tests against the interpreter's native pydantic module."""

from pathlib import Path

import pytest
from tests import test_type_adapter


def run_module(module, filename):
    """Run every retained function, including rows not listed in the expected inventory."""
    passed = []
    failed = []
    for name in module._monty_test_names:
        function = getattr(module, name)
        nodeid = f'{filename}::{name}'
        calls = [(nodeid, {})]
        if function in pytest.mark.cases:
            names, parameters = pytest.mark.cases[function]
            calls = []
            for row in parameters:
                assert row.id is not None, nodeid
                calls.append((f'{nodeid}[{row.id}]', dict(zip(names, row.values))))
        for case, kwargs in calls:
            try:
                function(**kwargs)
            except Exception as exc:
                failed.append(case)
                print(f'FAIL {case}: {type(exc).__name__}: {exc}')
            else:
                passed.append(case)
                print(f'PASS {case}')
    assert not failed, failed
    return passed


expected = Path('/suite/nodeids.txt').read_text().splitlines()
assert expected and len(expected) == len(set(expected)), 'empty or duplicate reference IDs'
actual = run_module(test_type_adapter, 'tests/test_type_adapter.py')
assert len(actual) == len(set(actual)), 'duplicate Monty IDs'
missing = set(expected) - set(actual)
unexpected = set(actual) - set(expected)
assert not (missing or unexpected), (missing, unexpected)
print(f'{len(actual)} passed')
