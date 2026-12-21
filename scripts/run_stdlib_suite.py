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

# This runs inside Monty, where the vendored unittest has no runner.
MONTY_RUNNER = """
import sys as _monty_sys


def _monty_run_unittest(cls, method):
    test = getattr(cls, method)
    if getattr(cls, '__unittest_skip__', False) or getattr(test, '__unittest_skip__', False):
        why = getattr(cls, '__unittest_skip_why__', '') or getattr(test, '__unittest_skip_why__', '')
        print(f'Monty skipped test {cls.__name__}.{method}: {why}')
        return
    case = cls(method)
    errors = []
    primary_failed = True
    try:
        case.setUp()
        try:
            getattr(case, method)()
        except BaseException:
            try:
                case.tearDown()
            except BaseException as exc:
                errors.append(('tearDown', exc))
            raise
        else:
            case.tearDown()
        primary_failed = False
    finally:
        while case._cleanups:
            function, args, kwargs = case._cleanups.pop()
            try:
                function(*args, **kwargs)
            except BaseException as exc:
                errors.append(('cleanup', exc))
        for phase, exc in errors[0 if primary_failed else 1:]:
            print(f'Additional {phase} failure: {exc!r}', file=_monty_sys.stderr)
        if errors and not primary_failed:
            raise errors[0][1]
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


def monty_sources(
    root: str, path: str, name: str, exclude: dict[str, str] | None, isolated: bool, *, report_excluded: bool = True
) -> list[tuple[str | None, str]]:
    """Generate snippets and the test IDs of isolated runs."""
    exclude = exclude or {}
    discovered: set[str] = set()
    calls: list[tuple[str, str]] = []
    for test_id, cls, method in discover(root, path, name):
        if test_id in discovered:
            raise RuntimeError(f'{name}: unittest discovered {test_id} twice')
        discovered.add(test_id)
        if test_id in exclude:
            if report_excluded:
                print(f'Monty excluded test {test_id}: {exclude[test_id]}', file=sys.stderr)
        else:
            calls.append((test_id, f'_monty_run_unittest(_monty_suite.{cls}, {method!r})\n'))
    if stale := exclude.keys() - discovered:
        raise RuntimeError(f'skips.toml: {name} did not discover {", ".join(sorted(stale))}')
    if not calls:
        raise RuntimeError(f'{name}: no tests selected on Monty')
    prelude = f'import {name} as _monty_suite\n{MONTY_RUNNER}\n'
    if isolated:
        return [(test_id, prelude + call) for test_id, call in calls]
    return [(None, prelude + ''.join(call for _, call in calls))]


def run(root: str, path: str, name: str) -> str:
    """Run the full suite, including methods excluded on Monty."""
    with _load_suite(root, path, name) as (_, suite):
        output = io.StringIO()
        result = unittest.TextTestRunner(stream=output, verbosity=2, buffer=True).run(suite)
        if not result.wasSuccessful() or not result.testsRun:
            raise RuntimeError(output.getvalue())
        return output.getvalue() if result.skipped else ''
