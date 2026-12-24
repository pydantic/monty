"""Run the selected pristine tests and export their fixture signatures, never their values."""

import inspect
import io
import json
import os
from contextlib import redirect_stderr, redirect_stdout
from pathlib import Path

import pytest
from _pytest.python import get_direct_param_fixture_func


class ReferenceCases:
    """Record pytest's fixture closure in setup order, keeping direct parametrization separate."""

    def __init__(self) -> None:
        self.passed: list[str] = []
        self.modules: dict[str, dict] = {}
        self.skipped: list[str] = []
        self.order: list[str] = []

    def pytest_collection_finish(self, session: pytest.Session) -> None:
        for item in session.items:
            if not isinstance(item, pytest.Function) or item.cls is not None:
                raise ValueError(f'{item.nodeid}: expected a module-level test function')
            filename = item.nodeid.split('::')[0]
            module = self.modules.setdefault(filename, {'fixtures': {}, 'tests': {}})
            self.order.append(item.nodeid)
            marks = list(item.iter_markers('parametrize'))
            if len(marks) > 1 or any(mark.kwargs.get('indirect') or mark.kwargs.get('scope') for mark in marks):
                raise ValueError(f'{item.nodeid}: only a single direct parametrize mark is supported')
            info = item._fixtureinfo
            callspec = getattr(item, 'callspec', None)
            direct = set()
            names = []
            for name in item.fixturenames:
                if name == 'request':
                    names.append(name)
                    continue
                definitions = info.name2fixturedefs[name]
                if len(definitions) != 1:
                    raise ValueError(f'{item.nodeid}: fixture overrides are not supported: {name}')
                definition = definitions[0]
                if definition.func is get_direct_param_fixture_func:
                    direct.add(name)
                    continue
                factory = definition.func
                if (
                    factory.__module__ != item.module.__name__
                    or definition.scope not in ('function', 'module')
                    or (definition.params is not None and not isinstance(definition.ids, tuple))
                    or inspect.iscoroutinefunction(factory)
                    or inspect.isasyncgenfunction(factory)
                ):
                    raise ValueError(f'{item.nodeid}: unsupported fixture {name!r}')
                names.append(name)
                module['fixtures'][name] = {
                    'binding': factory.__name__,
                    'scope': definition.scope,
                    'autouse': definition._autouse,
                    'arguments': list(definition.argnames),
                    'generator': inspect.isgeneratorfunction(factory),
                }
            if any(direct.intersection(module['fixtures'][name]['arguments']) for name in names if name != 'request'):
                raise ValueError(
                    f'{item.nodeid}: fixtures depending on direct test parameters need pseudo-fixture defs'
                )
            # Each fixture contributes an ID component; all names of a single direct mark contribute one together.
            axes = list(dict.fromkeys(None if name in direct else name for name in callspec.params)) if callspec else []
            metadata = {'arguments': list(info.argnames), 'fixtures': names, 'axes': axes}
            if module['tests'].setdefault(item.originalname, metadata) != metadata:
                raise ValueError(f'{item.nodeid}: fixture closure varies between parameter rows')

    def pytest_runtest_logreport(self, report: pytest.TestReport) -> None:
        if report.skipped or hasattr(report, 'wasxfail'):
            self.skipped.append(report.nodeid)
        elif report.when == 'call' and report.passed:
            self.passed.append(report.nodeid)


class LifecycleCheck:
    """Capture failure phases and teardown order from stock pytest as the sandbox oracle."""

    def __init__(self) -> None:
        self.trace: list[str] = []
        self.errors: list[list[str]] = []

    def pytest_collection_finish(self, session: pytest.Session) -> None:
        self.trace = session.items[0].module.trace

    def pytest_runtest_makereport(self, item: pytest.Item, call: pytest.CallInfo) -> None:
        if call.excinfo is not None:
            self.errors.append([item.nodeid, call.when, call.excinfo.typename, str(call.excinfo.value)])


def run_pytest(selectors: list[str], plugins: list) -> pytest.ExitCode:
    """Run only the named release tests without local configuration or plugin discovery."""
    return pytest.main(
        [
            '-c',
            os.devnull,
            '--rootdir=.',
            '-o',
            'markers=thread_unsafe: test must run serially (the reference runner is single-threaded)',
            '--noconftest',
            '--import-mode=importlib',
            '-p',
            'no:cacheprovider',
            '-v',
            *selectors,
        ],
        plugins=plugins,
    )


def main() -> None:
    """Publish metadata only if the reference cohort and the separate lifecycle check agree with their inventories."""
    vendor = Path(__file__).resolve().parent
    expected = (vendor / 'nodeids.txt').read_text(encoding='utf-8').splitlines()
    os.chdir(vendor / 'work/reference')
    cases = ReferenceCases()
    result = run_pytest(expected, [cases])
    if result != pytest.ExitCode.OK:
        raise SystemExit(result)
    assert sorted(cases.passed) == sorted(expected)
    assert not cases.skipped, cases.skipped

    contract = ReferenceCases()
    lifecycle = LifecycleCheck()
    output = io.StringIO()
    with redirect_stdout(output), redirect_stderr(output):
        result = run_pytest(['tests/fixture_lifecycle.py'], [contract, lifecycle])
    expected_errors = [
        [f'tests/fixture_lifecycle.py::test_{name}[{param}]', phase, 'ValueError', message]
        for param in ('first', 'second')
        for name, phase, message in (
            ('body_failure', 'call', 'test body failed'),
            ('setup_failure', 'setup', 'fixture setup failed'),
            ('teardown_failure', 'teardown', 'fixture teardown failed'),
        )
    ]
    if result != pytest.ExitCode.TESTS_FAILED or sorted(lifecycle.errors) != sorted(expected_errors):
        raise RuntimeError(output.getvalue())
    metadata = {
        'suites': cases.modules,
        'order': cases.order,
        'contract': contract.modules,
        'contract_order': contract.order,
        'errors': lifecycle.errors,
        'trace': lifecycle.trace,
    }
    collection = vendor / 'work/collection'
    collection.mkdir(exist_ok=True)
    (collection / 'fixtures.json').write_text(json.dumps(metadata, indent=2), encoding='utf-8')


if __name__ == '__main__':
    main()
