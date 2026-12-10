"""Discover CPython unittest cases and run them on either interpreter."""

import io
import os
import sys
import unittest
from collections.abc import Generator, Iterator
from contextlib import contextmanager
from importlib import import_module
from importlib.util import module_from_spec, spec_from_file_location
from pathlib import Path
from types import ModuleType

MONTY_REPORT = """
_result = _monty_unittest.TestResult()
_result.failfast = True
_monty_unittest.BaseTestSuite(_cases).run(_result)
for _case, _why in _result.skipped:
    print(f'Monty skipped test {_case.id()}: {_why}')
if not _result.wasSuccessful():
    _problems = [f'{_case.id()}: {_message}' for _case, _message in _result.failures + _result.errors]
    _problems.extend(f'{_case.id()}: unexpected success' for _case in _result.unexpectedSuccesses)
    raise AssertionError('\\n'.join(_problems))
"""


def _load_module(name: str, path: Path) -> ModuleType:
    spec = spec_from_file_location(name, path)
    if spec is None or spec.loader is None:
        raise ImportError(f'cannot load {name} from {path}')
    module = module_from_spec(spec)
    sys.modules[name] = module
    spec.loader.exec_module(module)
    return module


def _test_modules() -> list[str]:
    return [name for name in list(sys.modules) if name == 'test' or name.startswith('test.')]


@contextmanager
def _load_suite(root: str, path: str, name: str) -> Generator[tuple[ModuleType, unittest.TestSuite]]:
    # Use the pinned test.support and fixtures, but keep interpreter-provided unittest and the rest of Lib.
    # Restore the real environment while upstream suites run, in case test_fixtures installed VirtualEnviron.
    previous = {name: sys.modules.pop(name) for name in _test_modules()}
    saved_environ = os.environ
    saved_getenv = os.getenv
    if hasattr(os, '_monty_original_environ'):
        os.environ = os._monty_original_environ  # pyright: ignore[reportAttributeAccessIssue,reportUnknownMemberType]
    if hasattr(os, '_monty_original_getenv'):
        os.getenv = os._monty_original_getenv  # pyright: ignore[reportAttributeAccessIssue,reportUnknownMemberType]
    try:
        _load_module('test', Path(root) / '__init__.py')
        import_module(name.rpartition('.')[0])
        module = _load_module(name, Path(path))
        loader = unittest.TestLoader()
        suite = loader.loadTestsFromModule(module)
        if loader.errors:
            raise RuntimeError('\n'.join(map(str, loader.errors)))
        if not suite.countTestCases():
            raise RuntimeError(f'{name}: unittest discovered no tests')
        yield module, suite
    finally:
        os.environ = saved_environ
        os.getenv = saved_getenv
        for name in _test_modules():
            del sys.modules[name]
        sys.modules.update(previous)


def _cases(suite: unittest.TestSuite) -> Iterator[unittest.TestCase]:
    for item in suite:
        if isinstance(item, unittest.TestSuite):
            yield from _cases(item)
        else:
            yield item


def discover(root: str, path: str, name: str) -> list[tuple[str, str, str]]:
    """Return exact IDs and their module-level class and method names for Monty."""
    with _load_suite(root, path, name) as (module, suite):
        cases: list[tuple[str, str, str]] = []
        for case in _cases(suite):
            cls = type(case)
            method = case._testMethodName
            test_id = case.id()
            if (
                not cls.__name__.isidentifier()
                or not method.isidentifier()
                or getattr(module, cls.__name__, None) is not cls
                or test_id != f'{name}.{cls.__name__}.{method}'
            ):
                raise RuntimeError(f'{test_id}: Monty requires a module-level TestCase and a named method')
            cases.append((test_id, cls.__name__, method))
        return cases


def monty_source(
    root: str, path: str, name: str, exclude: dict[str, str] | None, *, report_excluded: bool = True
) -> str:
    """Generate a Monty snippet for the discovered tests, checking exclusions for stale IDs."""
    exclude = exclude or {}
    discovered: set[str] = set()
    cases: list[str] = []
    for test_id, cls, method in discover(root, path, name):
        if test_id in discovered:
            raise RuntimeError(f'{name}: unittest discovered {test_id} twice')
        discovered.add(test_id)
        if test_id in exclude:
            if report_excluded:
                print(f'Monty excluded test {test_id}: {exclude[test_id]}', file=sys.stderr)
        else:
            cases.append(f'    _monty_suite.{cls}({method!r}),\n')
    if stale := exclude.keys() - discovered:
        raise RuntimeError(f'skips.toml: {name} did not discover {", ".join(sorted(stale))}')
    if not cases:
        raise RuntimeError(f'{name}: no tests selected on Monty')
    return (
        f'import unittest as _monty_unittest\nimport {name} as _monty_suite\n'
        '_cases = [\n' + ''.join(cases) + ']\n' + MONTY_REPORT
    )


def run(root: str, path: str, name: str) -> str:
    """Run the full suite, including methods excluded on Monty."""
    with _load_suite(root, path, name) as (_, suite):
        output = io.StringIO()
        result = unittest.TextTestRunner(stream=output, verbosity=2, buffer=True).run(suite)
        if not result.wasSuccessful() or not result.testsRun:
            raise RuntimeError(output.getvalue())
        return output.getvalue() if result.skipped else ''
