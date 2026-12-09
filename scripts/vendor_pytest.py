"""Prepare pinned pytest dependencies and Pydantic tests using the shared stdlib patch workflow."""

from __future__ import annotations

import argparse
import fnmatch
import hashlib
import shutil
import tarfile
import tomllib
import urllib.request
import zipfile
from collections.abc import Iterable
from dataclasses import dataclass
from pathlib import Path, PurePosixPath, PureWindowsPath
from tempfile import TemporaryDirectory

from vendor_common import REPO, PatchError, apply_patches, make_patch, sync_tree

CONFIG = REPO / 'crates/monty-datatest/vendor/pydantic'
WORK = CONFIG / 'work'


@dataclass(frozen=True)
class Project:
    """Describe one immutable source artifact and the files exposed to patches."""

    name: str
    url: str
    sha256: str
    prefix: str
    include: list[str]


def prepare(*, check: bool = False, offline: bool = False) -> None:
    """Recreate complete source files, apply reasoned patches, and merge non-overlapping projects for mounting."""
    expected = {
        WORK / 'site' / name: (CONFIG / name).read_text(encoding='utf-8')
        for name in ('nodeids.txt', 'fixture_items.py')
    }
    contract = (CONFIG / 'fixture_lifecycle.py').read_text(encoding='utf-8')
    for tree in ('reference', 'site'):
        expected[WORK / tree / 'tests/fixture_lifecycle.py'] = contract
    for project in projects():
        upstream = sources(project, offline=offline)
        if project.name == 'pydantic-tests':
            expected.update({WORK / 'reference' / name: text for name, text in upstream.items()})
            expected[WORK / 'site/suite_modules.py'] = module_registry(upstream)
        patched = apply_patches(upstream, sorted((CONFIG / 'patches' / project.name).glob('*.patch')))
        for name, text in patched.items():
            destination = WORK / 'site' / name
            if destination in expected:
                raise ValueError(f'Projects overlap at {name}')
            expected[destination] = text
    sync_tree(expected, (WORK / 'site', WORK / 'reference'), check=check, hint='run make prepare-pydantic-tests')


def module_registry(sources: Iterable[str]) -> str:
    """Import every staged test module in Monty, independently of the reference node IDs."""
    imports: list[str] = []
    entries: list[str] = []
    for name in sorted(sources):
        path = PurePosixPath(name)
        if path.parts[0] != 'tests' or not path.match('test_*.py'):
            continue
        parts = path.with_suffix('').parts
        if not all(part.isidentifier() for part in parts):
            raise ValueError(f'Invalid test module path: {name}')
        alias = f'module_{len(imports)}'
        imports.append(f'import {".".join(parts)} as {alias}')
        entries.append(f'    {name!r}: {alias},')
    return '\n'.join([*imports, '', 'modules = {', *entries, '}', ''])


def projects() -> list[Project]:
    """Read the source pins; file selection is at file boundaries, never at Python definition boundaries."""
    manifest = tomllib.loads((CONFIG / 'vendor.toml').read_text(encoding='utf-8'))
    return [Project(name=name, **values) for name, values in manifest['projects'].items()]


def sources(project: Project, *, offline: bool = False) -> dict[str, str]:
    """Read only verified regular UTF-8 files; archives are never installed or executed on the host."""
    cache = WORK / 'cache'
    cache.mkdir(parents=True, exist_ok=True)
    artifact = cache / f'{project.sha256}.archive'
    if not artifact.exists():
        if offline:
            raise FileNotFoundError(f'Artifact not cached for {project.name}; run without --offline once')
        with TemporaryDirectory(dir=cache) as temp:
            pending = Path(temp) / 'download'
            with urllib.request.urlopen(project.url, timeout=60) as response, pending.open('wb') as output:
                shutil.copyfileobj(response, output)
            verify(pending, project.sha256)
            pending.replace(artifact)
    verify(artifact, project.sha256)
    result: dict[str, str] = {}
    if zipfile.is_zipfile(artifact):
        with zipfile.ZipFile(artifact) as archive:
            for info in archive.infolist():
                name = selected_name(info.filename, project)
                if name is not None and not info.is_dir():
                    result[name] = archive.read(info).decode('utf-8')
    else:
        with tarfile.open(artifact, 'r:gz') as archive:
            for member in archive:
                name = selected_name(member.name, project)
                if name is not None:
                    if not member.isfile():
                        raise ValueError(f'Not a regular source file: {member.name}')
                    source = archive.extractfile(member)
                    if source is None:
                        raise ValueError(f'Missing archive member: {member.name}')
                    with source:
                        result[name] = source.read().decode('utf-8')
    if not result:
        raise ValueError(f'No sources selected for {project.name}')
    return result


def selected_name(name: str, project: Project) -> str | None:
    """Accept declared paths only, rejecting traversal rather than extracting archives onto the filesystem."""
    if not name.startswith(project.prefix):
        return None
    relative = name[len(project.prefix) :]
    path = PurePosixPath(relative)
    if path.is_absolute() or '..' in path.parts or '\\' in relative or PureWindowsPath(relative).drive:
        raise ValueError(f'Invalid source path: {name}')
    return relative if any(fnmatch.fnmatchcase(relative, pattern) for pattern in project.include) else None


def verify(path: Path, expected: str) -> None:
    """Reject modified downloads and cache entries before parsing the archive."""
    with path.open('rb') as file:
        actual = hashlib.file_digest(file, 'sha256').hexdigest()
    if actual != expected:
        raise ValueError(f'Wrong SHA256 for {path.name}: {actual}, expected {expected}')


def main() -> None:
    """Expose the same prepare/check/make-patch cycle as stdlib vendoring."""
    parser = argparse.ArgumentParser(description=__doc__)
    mode = parser.add_mutually_exclusive_group()
    mode.add_argument('--check', action='store_true')
    mode.add_argument('--make-patch', metavar='NAME')
    parser.add_argument('--project', choices=[project.name for project in projects()])
    parser.add_argument('--reason')
    parser.add_argument('--offline', action='store_true')
    args = parser.parse_args()
    if args.make_patch:
        if not args.project or not (args.reason or '').strip():
            parser.error('--make-patch requires --project and --reason')
        project = next(project for project in projects() if project.name == args.project)
        make_patch(
            args.make_patch,
            args.reason,
            sources(project, offline=args.offline),
            WORK / 'site',
            CONFIG / 'patches' / project.name,
        )
    else:
        if args.project or args.reason:
            parser.error('--project and --reason require --make-patch')
        prepare(check=args.check, offline=args.offline)
        print(f'{"checked" if args.check else "prepared"} patched sources in {WORK / "site"}')


if __name__ == '__main__':
    try:
        main()
    except PatchError as error:
        raise SystemExit(str(error)) from None
