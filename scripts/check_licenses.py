"""Check the licence texts that ship with the CPython stdlib and typeshed."""

import argparse
import sys
import tarfile
import tomllib
import zipfile
from email import policy
from email.parser import BytesParser
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
MONTY = ROOT / 'crates/monty'
STDLIB = MONTY / 'stdlib'
TYPESHED = ROOT / 'crates/monty-typeshed'
RUNTIME = ROOT / 'crates/monty-runtime'
RUNTIME_EXPRESSION = 'MIT AND Python-2.0.1 AND Apache-2.0'
JS_RUNTIME = ROOT / 'crates/monty-js-runtime'
# the notices shipped by the quickjs-oxide-regexp release that monty-js links
REGEXP = JS_RUNTIME / 'third_party/quickjs-oxide-regexp'
JS_RUNTIME_EXPRESSION = 'MIT AND Unicode-3.0'


def main() -> None:
    """Regenerate licence bundles or verify source copies and release archives."""
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--write', action='store_true', help='regenerate the licences used by release packages')
    parser.add_argument('--crates', type=Path, help='check .crate archives in this directory')
    parser.add_argument('--wheels', type=Path, nargs='+', default=[], help='check the runtime wheel archives')
    parser.add_argument('--sdist', type=Path, nargs='+', default=[], help='check the runtime source archives')
    args = parser.parse_args()

    mit = (ROOT / 'LICENSE').read_bytes()
    runtime = b'\n'.join(
        (
            mit,
            b'=== CPython standard library ===\n',
            (STDLIB / 'NOTICE').read_bytes(),
            (STDLIB / 'LICENSE').read_bytes(),
            b'=== typeshed ===\n',
            b'Monty uses a filtered and adapted subset of the typeshed standard library stubs.\n',
            (TYPESHED / 'vendor/typeshed/LICENSE').read_bytes(),
        )
    )
    js_runtime = b'\n'.join(
        (
            mit,
            b'=== quickjs-oxide-regexp ===\n',
            *(
                (REGEXP / name).read_bytes()
                for name in (
                    'LICENSE',
                    'NOTICE',
                    'LICENSES/QuickJS-MIT.txt',
                    'LICENSES/Unicode-3.0.txt',
                    'LICENSES/Libm.txt',
                )
            ),
        )
    )
    generated = {
        MONTY / 'LICENSE': mit,
        TYPESHED / 'LICENSE': mit,
        RUNTIME / 'LICENSE': runtime,
        JS_RUNTIME / 'LICENSE': js_runtime,
    }
    verify_regexp_version()
    for path, expected in generated.items():
        if args.write:
            path.write_bytes(expected)
        elif not path.is_file() or path.read_bytes() != expected:
            sys.exit(f'{path.relative_to(ROOT)} is out of date; run `make update-licenses`')

    if args.crates:
        verify_crates(args.crates)
    bundles = {
        'pydantic-monty-runtime': (RUNTIME_EXPRESSION, runtime),
        'pydantic-monty-js-runtime': (JS_RUNTIME_EXPRESSION, js_runtime),
    }
    for wheel in args.wheels:
        verify_wheel(wheel, bundles)
    sdists = {
        'pydantic_monty_runtime': (RUNTIME, runtime),
        'pydantic_monty_js_runtime': (JS_RUNTIME, js_runtime),
    }
    for sdist in args.sdist:
        distribution = sdist.name.rsplit('-', 1)[0]
        if distribution not in sdists:
            sys.exit(f'{sdist.name}: unexpected worker source archive')
        crate, expected = sdists[distribution]
        verify_runtime_sdist(sdist, crate, expected)
    print('vendored licence files are in sync')


def verify_crates(directory: Path) -> None:
    """Check that source archives contain the original notices, not only an SPDX expression."""
    workspace = tomllib.loads((ROOT / 'Cargo.toml').read_text())
    version = workspace['workspace']['package']['version']
    notices = {
        'monty': ('LICENSE', 'stdlib/LICENSE', 'stdlib/NOTICE'),
        'monty-typeshed': ('LICENSE', 'vendor/typeshed/LICENSE'),
        'monty-runtime': ('LICENSE',),
        'monty-js-runtime': ('LICENSE',),
    }
    for crate, names in notices.items():
        archive = directory / f'{crate}-{version}.crate'
        with tarfile.open(archive) as package:
            for name in names:
                verify_tar_license(package, f'{crate}-{version}/{name}', (ROOT / 'crates' / crate / name).read_bytes())


def verify_regexp_version() -> None:
    """Check the vendored regexp notices belong to the release Cargo.lock pins."""
    vendored = (REGEXP / 'VERSION').read_text().strip()
    lock = tomllib.loads((ROOT / 'Cargo.lock').read_text())
    locked = [p['version'] for p in lock['package'] if p['name'] == 'quickjs-oxide-regexp']
    if locked != [vendored]:
        sys.exit(f'{REGEXP.relative_to(ROOT)} holds the notices of {vendored}, but Cargo.lock pins {locked}')


def verify_runtime_sdist(archive: Path, crate: Path, expected: bytes) -> None:
    """Verify the published licence and the copy used to build a wheel from the sdist."""
    prefix = archive.name.removesuffix('.tar.gz')
    with tarfile.open(archive) as package:
        verify_tar_license(package, f'{prefix}/LICENSE', expected)
        verify_tar_license(package, f'{prefix}/{crate.relative_to(ROOT).as_posix()}/LICENSE', expected)


def verify_tar_license(package: tarfile.TarFile, path: str, expected: bytes) -> None:
    """Compare an archive member against the published licence source without extracting it."""
    try:
        source = package.extractfile(path)
    except KeyError:
        source = None
    if source is None:
        sys.exit(f'{package.name}: missing licence file {path}')
    with source:
        if source.read() != expected:
            sys.exit(f'{package.name}: {path} does not match the source')


def verify_wheel(wheel: Path, bundles: dict[str, tuple[str, bytes]]) -> None:
    """Check PEP 639 metadata and the accompanying licence bundle in a worker wheel."""
    with zipfile.ZipFile(wheel) as package:
        (metadata_path,) = (name for name in package.namelist() if name.endswith('.dist-info/METADATA'))
        metadata = BytesParser(policy=policy.default).parsebytes(package.read(metadata_path), headersonly=True)
        if metadata['Name'] not in bundles:
            sys.exit(f'{wheel.name}: unexpected worker distribution {metadata["Name"]}')
        expression, expected = bundles[metadata['Name']]
        if metadata['License-Expression'] != expression:
            sys.exit(f'{wheel.name}: expected License-Expression: {expression}')
        if metadata.get_all('License-File') != ['LICENSE']:
            sys.exit(f'{wheel.name}: expected License-File: LICENSE')
        if package.read(f'{Path(metadata_path).parent.as_posix()}/licenses/LICENSE') != expected:
            sys.exit(f'{wheel.name}: LICENSE does not match the source')


if __name__ == '__main__':
    main()
