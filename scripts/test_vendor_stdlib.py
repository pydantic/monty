"""Regression tests for the vendored CPython test archive."""

import hashlib
import io
import unittest
from pathlib import Path
from tempfile import TemporaryDirectory
from unittest.mock import patch

from run_stdlib_suite import monty_sources
from vendor_stdlib import open_test_archive, slice_tests, write_test_slice


class StdlibSliceTests(unittest.TestCase):
    def test_writes_lf_for_patching(self) -> None:
        with TemporaryDirectory() as temp:
            path = Path(temp) / 'suite.py'
            path.write_bytes(b'class Suite:\r\n    def test_keep(self): pass\r\n')
            write_test_slice(path, {'Suite': ['test_keep']})
            self.assertEqual(path.read_bytes(), b'class Suite:\n    def test_keep(self): pass\n')

    def test_isolated_snippets_keep_unittest_ids(self) -> None:
        tests = [('test.suite.C.test_one', 'C', 'test_one'), ('test.suite.C.test_two', 'C', 'test_two')]
        with patch('run_stdlib_suite.discover', return_value=tests):
            isolated = monty_sources('', '', 'test.suite', None, True)
        self.assertEqual([test_id for test_id, _ in isolated], [item[0] for item in tests])
        self.assertEqual(
            [snippet.splitlines()[-1] for _, snippet in isolated],
            ["_monty_run_unittest(_monty_suite.C, 'test_one')", "_monty_run_unittest(_monty_suite.C, 'test_two')"],
        )

    def test_selects_methods_and_drops_unselected_class_decorators(self) -> None:
        source = """import unittest


@skip
class Omitted(unittest.TestCase):
    def test_omitted(self): pass


class Selected(unittest.TestCase):
    def setUp(self): pass

    @decorate
    def test_selected(self):
        self.assertEqual(1, 1)

    @skip
    def test_omitted(self): pass
"""
        self.assertEqual(
            slice_tests(source, {'Selected': ['test_selected']}),
            """import unittest


class Selected(unittest.TestCase):
    def setUp(self): pass

    @decorate
    def test_selected(self):
        self.assertEqual(1, 1)
""",
        )
        with self.assertRaisesRegex(SystemExit, 'Selected does not define'):
            slice_tests(source, {'Selected': ['test_missing']})


class StdlibArchiveTests(unittest.TestCase):
    def test_archive_rejects_unverified_downloads_and_cache_hits(self) -> None:
        expected = hashlib.sha256(b'expected archive').hexdigest()
        error = f'has SHA-256 [0-9a-f]+, expected {expected}'
        with TemporaryDirectory() as temp, patch('vendor_stdlib.TEST_WORK', Path(temp)):
            cached = Path(temp) / 'cache' / 'example.tar.gz'
            with (
                patch('vendor_stdlib.urllib.request.urlopen', return_value=io.BytesIO(b'wrong download')),
                self.assertRaisesRegex(SystemExit, error),
                open_test_archive('example', expected),
            ):
                self.fail('unverified download opened')
            self.assertFalse(cached.exists())

            cached.write_bytes(b'wrong cache entry')
            with self.assertRaisesRegex(SystemExit, error), open_test_archive('example', expected):
                self.fail('unverified cache entry opened')
