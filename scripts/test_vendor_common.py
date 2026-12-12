"""Regression tests for vendor patch generation and suite preparation."""

import hashlib
import tarfile
import unittest
from io import BytesIO
from pathlib import Path
from tempfile import TemporaryDirectory
from unittest.mock import patch

import vendor_stdlib
from vendor_bytearray_tests import class_methods
from vendor_common import apply_patches, make_patch, write


class MakePatchTests(unittest.TestCase):
    def test_patch_name_cannot_escape_patch_dir(self) -> None:
        with TemporaryDirectory() as temp:
            root = Path(temp)
            for name in ('../outside', str(root / 'outside'), r'..\outside'):
                with self.subTest(name=name), self.assertRaisesRegex(SystemExit, 'without directory components'):
                    make_patch(name, 'reason', {}, root, root / 'patches')

    @patch.dict('os.environ', GIT_CONFIG_COUNT='1', GIT_CONFIG_KEY_0='core.autocrlf', GIT_CONFIG_VALUE_0='true')
    def test_patch_round_trips_non_lf_separators(self) -> None:
        with TemporaryDirectory() as temp:
            root = Path(temp)
            upstream = {'module.py': '# old\fform feed\u2028separator\n'}
            updated = {'module.py': '# new\fform feed\u2028separator\n'}
            source_dir = root / 'sources'
            patch_dir = root / 'patches'
            write(source_dir / 'module.py', updated['module.py'])
            with patch('vendor_common.REPO', root):
                make_patch('0001-module', 'reason', upstream, source_dir, patch_dir)
                result = apply_patches(upstream, [patch_dir / '0001-module.patch'])
            self.assertEqual(result, updated)


class BytearraySuiteTests(unittest.TestCase):
    def test_prepare_preserves_source_lines_and_writes_lf(self) -> None:
        source = b'class Example:\r\n    # form\ffeed\r\n    def selected(self):\r\n        return 42\r\n'
        strings = b'# another source\r\n'

        def suite(byte_tests: str, string_tests: str) -> str:
            self.assertEqual(string_tests.encode(), strings)
            return 'class Result:\n' + class_methods(byte_tests, 'Example', 'selected')

        with TemporaryDirectory() as temp:
            root = Path(temp)
            cache = root / 'cache'
            cache.mkdir()
            with tarfile.open(cache / 'example.tar.gz', 'w:gz') as archive:
                for name, data in [('test_bytes.py', source), ('string_tests.py', strings)]:
                    info = tarfile.TarInfo('cpython-example/Lib/test/' + name)
                    info.size = len(data)
                    archive.addfile(info, BytesIO(data))
            tree = root / 'generated'
            with patch.multiple(
                vendor_stdlib,
                REPO=root,
                TEST_WORK=root,
                TEST_TREE=tree,
                TEST_PATCHES=root / 'patches',
                bytearray_suite=suite,
            ):
                digest = hashlib.sha256((cache / 'example.tar.gz').read_bytes()).hexdigest()
                vendor_stdlib.prepare_tests('example', digest, [vendor_stdlib.BYTEARRAY_SUITE], tree)
            self.assertEqual(
                (tree / 'Lib' / vendor_stdlib.BYTEARRAY_SUITE).read_bytes(),
                b'class Result:\n    def selected(self):\r\n        return 42\r\n\n',
            )
