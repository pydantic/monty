"""Run the selected node IDs on the pristine, pinned release using stock pytest and Pydantic."""

import os
from pathlib import Path

import pytest


class PassedCases:
    """A deselection, skip or xfail must not count as a reference pass."""

    def __init__(self) -> None:
        self.nodeids: list[str] = []

    def pytest_runtest_logreport(self, report: pytest.TestReport) -> None:
        if report.when == 'call' and report.passed and not hasattr(report, 'wasxfail'):
            self.nodeids.append(report.nodeid)


def main() -> None:
    """Import only from the isolated environment, never the patched sandbox mount."""
    vendor = Path(__file__).resolve().parent
    expected = (vendor / 'nodeids.txt').read_text(encoding='utf-8').splitlines()
    os.chdir(vendor / 'work/reference')
    passed = PassedCases()
    result = pytest.main(
        [
            '-c',
            os.devnull,
            '--rootdir=.',
            '--noconftest',
            '--import-mode=importlib',
            '-p',
            'no:cacheprovider',
            '-v',
            *expected,
        ],
        plugins=[passed],
    )
    if result != pytest.ExitCode.OK:
        raise SystemExit(result)
    assert sorted(passed.nodeids) == sorted(expected)


if __name__ == '__main__':
    main()
