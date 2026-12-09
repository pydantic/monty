"""Offline tests for reading source artifacts before applying the stdlib vendor patches."""

from __future__ import annotations

import hashlib
import tarfile
import zipfile
from io import BytesIO
from pathlib import Path

import pytest
import vendor_pytest
from inline_snapshot import snapshot
from vendor_pytest import Project, module_registry, sources


def test_module_registry() -> None:
    """Every staged test file gets its own module even when two files share a basename."""
    files = ('tests/types/test_date.py', 'tests/conftest.py', 'tests/test_date.py', 'LICENSE')
    assert module_registry(files) == snapshot("""\
import tests.test_date as module_0
import tests.types.test_date as module_1

modules = {
    'tests/test_date.py': module_0,
    'tests/types/test_date.py': module_1,
}
""")


@pytest.mark.parametrize('format_', ['wheel', 'tar.gz'])
def test_pinned_sources(tmp_path: Path, monkeypatch: pytest.MonkeyPatch, format_: str) -> None:
    """Preserve complete files and reject a changed cached artifact before trying to parse it."""
    files = {
        'release/tests/test_api.py': b'def test_a(): pass\n\ndef test_b(): pass\n',
        'release/pydantic/__init__.py': b'raise RuntimeError("never import on host")\n',
    }
    artifact = tmp_path / 'upstream'
    if format_ == 'wheel':
        with zipfile.ZipFile(artifact, 'w') as wheel:
            for name, data in files.items():
                wheel.writestr(name, data)
    else:
        with tarfile.open(artifact, 'w:gz') as archive:
            for name, data in files.items():
                info = tarfile.TarInfo(name)
                info.size = len(data)
                archive.addfile(info, BytesIO(data))
    work = tmp_path / 'work'
    monkeypatch.setattr(vendor_pytest, 'WORK', work)
    digest = hashlib.sha256(artifact.read_bytes()).hexdigest()
    project = Project('example', artifact.as_uri(), digest, 'release/', ['tests/*.py'])
    assert sources(project) == snapshot({'tests/test_api.py': 'def test_a(): pass\n\ndef test_b(): pass\n'})
    artifact.unlink()
    assert sources(project, offline=True) == snapshot(
        {'tests/test_api.py': 'def test_a(): pass\n\ndef test_b(): pass\n'}
    )
    cached = work / 'cache' / f'{digest}.archive'
    cached.write_bytes(b'changed')
    with pytest.raises(ValueError) as exc:
        sources(project, offline=True)
    actual = hashlib.sha256(b'changed').hexdigest()
    assert str(exc.value) == f'Wrong SHA256 for {cached.name}: {actual}, expected {digest}'
