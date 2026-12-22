"""Run the retained Pydantic tests with the checkout's native adapter and sandbox-local fixtures."""

import json
from pathlib import Path

from fixture_items import run_modules
from suite_modules import modules
from tests import fixture_lifecycle

metadata = json.loads(Path('/collection/fixtures.json').read_text())
contract = 'tests/fixture_lifecycle.py'
passed, failures = run_modules(
    {contract: fixture_lifecycle}, metadata['contract'], metadata['contract_order'], report=False
)
assert sorted(passed) == sorted(set(metadata['contract_order']) - {error[0] for error in metadata['errors']})
assert failures == metadata['errors']
assert fixture_lifecycle.trace == metadata['trace']
print('Fixture setup, call failures, and finalizers match stock pytest')

expected = Path('/suite/nodeids.txt').read_text().splitlines()
assert expected and len(expected) == len(set(expected)), 'empty or duplicate reference IDs'
actual, failed = run_modules(modules, metadata['suites'], metadata['order'])
assert not failed, failed
assert len(actual) == len(set(actual)), 'duplicate Monty IDs'
missing = set(expected) - set(actual)
unexpected = set(actual) - set(expected)
assert not (missing or unexpected), (missing, unexpected)
print(f'{len(actual)} passed')
