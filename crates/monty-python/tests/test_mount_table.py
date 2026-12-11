"""Tests for MountDir filesystem mount support.

These test the Rust-backed mount system that services filesystem operations
on the host side of the worker pool, with optional Python fallback for
non-filesystem ops via `os=`.

Mounts are host-side: a `MountDir` only contributes its configuration
(virtual path, host path, mode, resource limits) — the pool builds a fresh mount
table per feed and answers the worker's filesystem OS calls itself.
`'overlay'` writes are visible within one `feed_run` call and discarded when
the feed ends; `'read-write'` mounts write through to the real host
directory.
"""

import os
import sys
import tempfile
from collections.abc import Generator
from pathlib import Path, PurePosixPath
from typing import Literal

import pytest
from conftest import RunMonty
from inline_snapshot import snapshot

from pydantic_monty import (
    NOT_HANDLED,
    ExternalModule,
    Monty,
    MontyFileHandle,
    MontyRuntimeError,
    MontySession,
    MontySyntaxError,
    MontyTypingError,
    MountDir,
)


@pytest.fixture
def test_dir() -> Generator[Path, None, None]:
    """Creates a temporary directory with test files."""
    with tempfile.TemporaryDirectory() as tmpdir:
        p = Path(tmpdir)
        (p / 'hello.txt').write_text('hello world')
        (p / 'data.bin').write_bytes(b'\x00\x01\x02')
        (p / 'subdir').mkdir()
        (p / 'subdir' / 'nested.txt').write_text('nested content')
        yield p


def assert_mount_reusable(monty_run: RunMonty, md: MountDir) -> None:
    """Assert that a previously used MountDir config works in a fresh run."""
    result = monty_run("from pathlib import Path; Path('/data/subdir/nested.txt').read_text()", mount=md)
    assert result == snapshot('nested content')


# =============================================================================
# MountDir validation
# =============================================================================


def test_mount_directory_repr(test_dir: Path):
    md = MountDir(host_path=str(test_dir), virtual_path='/data', mode='read-only')
    assert 'MountDir' in repr(md)
    assert '/data' in repr(md)


def test_mount_close_releases_the_directory(monty_run: RunMonty, test_dir: Path):
    md = MountDir(host_path=str(test_dir), virtual_path='/data', mode='read-only')
    assert monty_run("from pathlib import Path; Path('/data/hello.txt').read_text()", mount=md) == snapshot(
        'hello world'
    )

    md.close()
    md.close()  # idempotent
    with pytest.raises(ValueError) as exc_info:
        monty_run("from pathlib import Path; Path('/data/hello.txt').read_text()", mount=md)
    assert str(exc_info.value) == snapshot("mount '/data' is closed")
    # The configuration it reports outlives the descriptor.
    assert md.virtual_path == snapshot('/data')


def test_mount_context_manager_closes(monty_run: RunMonty, test_dir: Path):
    with MountDir(host_path=str(test_dir), virtual_path='/data', mode='read-only') as md:
        assert monty_run("from pathlib import Path; Path('/data/hello.txt').read_text()", mount=md) == snapshot(
            'hello world'
        )
    with pytest.raises(ValueError):
        monty_run("from pathlib import Path; Path('/data/hello.txt').read_text()", mount=md)


def test_mount_directory_invalid_mode():
    with pytest.raises(ValueError) as exc_info:
        MountDir(host_path='/tmp', virtual_path='/data', mode='invalid')  # pyright: ignore[reportArgumentType]
    assert str(exc_info.value) == snapshot("Invalid mode 'invalid', expected 'read-only', 'read-write', or 'overlay'")


def test_mount_directory_attributes(test_dir: Path):
    md = MountDir(host_path=str(test_dir), virtual_path='/data', mode='read-only')
    assert md.virtual_path == '/data'
    assert md.mode == 'read-only'
    # the default lives in monty-fs alone, so only its shape is checked here
    assert md.memory_usage_limit > 0

    limited = MountDir(host_path=str(test_dir), virtual_path='/limited', memory_usage_limit=1234)
    assert limited.memory_usage_limit == 1234


def test_mount_directory_accepts_path_object(test_dir: Path):
    """MountDir should accept both str and Path for host_path."""
    md_str = MountDir(host_path=str(test_dir), virtual_path='/data', mode='read-only')
    md_path = MountDir(host_path=test_dir, virtual_path='/data', mode='read-only')
    assert md_path.virtual_path == '/data'
    assert md_path.host_path == md_str.host_path


def test_mount_memory_usage_limit_is_enforced(monty_run: RunMonty, test_dir: Path):
    md = MountDir(host_path=test_dir, virtual_path='/data', mode='overlay', memory_usage_limit=1000)
    code = """
from pathlib import Path
p = Path('/data/retained.bin')
p.write_bytes(b'a' * 500)
p.read_bytes()
"""
    with pytest.raises(MontyRuntimeError) as exc_info:
        monty_run(code, mount=md)
    assert str(exc_info.value) == snapshot('MemoryError: mount memory usage limit of 1 KB exceeded')


def test_nonexistent_host_path():
    with pytest.raises(TypeError) as exc_info:
        MountDir(host_path='/nonexistent/path/that/does/not/exist', virtual_path='/data')
    assert str(exc_info.value) == snapshot(
        "cannot open host path '/nonexistent/path/that/does/not/exist': No such file or directory (os error 2)"
    )


def test_non_absolute_virtual_path(test_dir: Path):
    with pytest.raises(TypeError) as exc_info:
        MountDir(host_path=str(test_dir), virtual_path='relative')
    assert str(exc_info.value) == snapshot("virtual path must be absolute, got: 'relative'")


# =============================================================================
# Read operations (read-only mount)
# =============================================================================


def test_read_text(monty_run: RunMonty, test_dir: Path):
    md = MountDir(host_path=str(test_dir), virtual_path='/data', mode='read-only')
    result = monty_run("from pathlib import Path; Path('/data/hello.txt').read_text()", mount=md)
    assert result == snapshot('hello world')


def test_read_bytes(monty_run: RunMonty, test_dir: Path):
    md = MountDir(host_path=str(test_dir), virtual_path='/data', mode='read-only')
    result = monty_run("from pathlib import Path; Path('/data/data.bin').read_bytes()", mount=md)
    assert result == snapshot(b'\x00\x01\x02')


def test_path_exists(monty_run: RunMonty, test_dir: Path):
    md = MountDir(host_path=str(test_dir), virtual_path='/data', mode='read-only')
    code = """
from pathlib import Path
exists_file = Path('/data/hello.txt').exists()
exists_dir = Path('/data/subdir').exists()
exists_missing = Path('/data/nope.txt').exists()
(exists_file, exists_dir, exists_missing)
"""
    result = monty_run(code, mount=md)
    assert result == snapshot((True, True, False))


def test_is_file_is_dir(monty_run: RunMonty, test_dir: Path):
    md = MountDir(host_path=str(test_dir), virtual_path='/data', mode='read-only')
    code = """
from pathlib import Path
(Path('/data/hello.txt').is_file(), Path('/data/hello.txt').is_dir(),
 Path('/data/subdir').is_file(), Path('/data/subdir').is_dir())
"""
    result = monty_run(code, mount=md)
    assert result == snapshot((True, False, False, True))


def test_iterdir(monty_run: RunMonty, test_dir: Path):
    md = MountDir(host_path=str(test_dir), virtual_path='/data', mode='read-only')
    code = """
from pathlib import Path
sorted([p.name for p in Path('/data').iterdir()])
"""
    result = monty_run(code, mount=md)
    assert result == snapshot(['data.bin', 'hello.txt', 'subdir'])


def test_stat(monty_run: RunMonty, test_dir: Path):
    md = MountDir(host_path=str(test_dir), virtual_path='/data', mode='read-only')
    code = """
from pathlib import Path
s = Path('/data/hello.txt').stat()
s.st_size
"""
    result = monty_run(code, mount=md)
    assert result == snapshot(11)


def test_read_nested(monty_run: RunMonty, test_dir: Path):
    md = MountDir(host_path=str(test_dir), virtual_path='/data', mode='read-only')
    result = monty_run("from pathlib import Path; Path('/data/subdir/nested.txt').read_text()", mount=md)
    assert result == snapshot('nested content')


# =============================================================================
# Write operations
# =============================================================================


def test_write_read_only_blocked(monty_run: RunMonty, test_dir: Path):
    md = MountDir(host_path=str(test_dir), virtual_path='/data', mode='read-only')
    with pytest.raises(MontyRuntimeError) as exc_info:
        monty_run("from pathlib import Path; Path('/data/new.txt').write_text('x')", mount=md)
    assert 'Read-only file system' in str(exc_info.value)


def test_write_read_write(monty_run: RunMonty, test_dir: Path):
    md = MountDir(host_path=str(test_dir), virtual_path='/data', mode='read-write')
    code = """
from pathlib import Path
Path('/data/new.txt').write_text('written by monty')
Path('/data/new.txt').read_text()
"""
    result = monty_run(code, mount=md)
    assert result == snapshot('written by monty')
    # Verify it was actually written to the host filesystem
    assert (test_dir / 'new.txt').read_text() == 'written by monty'


def test_overlay_write_doesnt_modify_host(monty_run: RunMonty, test_dir: Path):
    md = MountDir(host_path=str(test_dir), virtual_path='/data', mode='overlay')
    code = """
from pathlib import Path
Path('/data/overlay_file.txt').write_text('overlay content')
Path('/data/overlay_file.txt').read_text()
"""
    result = monty_run(code, mount=md)
    assert result == snapshot('overlay content')
    # Verify host filesystem was NOT modified
    assert not (test_dir / 'overlay_file.txt').exists()


def test_overlay_read_falls_through(monty_run: RunMonty, test_dir: Path):
    md = MountDir(host_path=str(test_dir), virtual_path='/data', mode='overlay')
    result = monty_run("from pathlib import Path; Path('/data/hello.txt').read_text()", mount=md)
    assert result == snapshot('hello world')


def test_overlay_discarded_across_runs(monty_run: RunMonty, test_dir: Path):
    """Overlay writes are worker-local: they do not persist to the next run."""
    md = MountDir(host_path=str(test_dir), virtual_path='/data', mode='overlay')
    monty_run("from pathlib import Path; Path('/data/transient.txt').write_text('run1')", mount=md)
    result = monty_run("from pathlib import Path; Path('/data/transient.txt').exists()", mount=md)
    assert result is False
    # Host filesystem was never modified either
    assert not (test_dir / 'transient.txt').exists()


def test_mount_reusable_after_runtime_error(monty_run: RunMonty, test_dir: Path):
    """A MountDir config works again after a run that raised mid-execution."""
    md = MountDir(host_path=str(test_dir), virtual_path='/data', mode='read-only')
    code = """
from pathlib import Path
Path('/data/hello.txt').read_text()
1 / 0
"""
    with pytest.raises(MontyRuntimeError) as exc_info:
        monty_run(code, mount=md)
    assert isinstance(exc_info.value.exception(), ZeroDivisionError)
    assert_mount_reusable(monty_run, md)


def test_mount_reusable_after_resource_error(monty_run: RunMonty, test_dir: Path):
    """A MountDir config works again after a run that hit a resource limit."""
    md = MountDir(host_path=str(test_dir), virtual_path='/data', mode='read-only')
    code = """
from pathlib import Path
Path('/data/hello.txt').read_text()
result = []
for i in range(1000):
    result.append('x' * 100)
len(result)
"""
    with pytest.raises(MontyRuntimeError) as exc_info:
        monty_run(code, mount=md, limits={'max_memory': 100})
    assert isinstance(exc_info.value.exception(), MemoryError)
    assert_mount_reusable(monty_run, md)


# =============================================================================
# Path operations
# =============================================================================


def test_mkdir_rmdir(monty_run: RunMonty, test_dir: Path):
    md = MountDir(host_path=str(test_dir), virtual_path='/data', mode='overlay')
    code = """
from pathlib import Path
Path('/data/newdir').mkdir()
exists = Path('/data/newdir').is_dir()
Path('/data/newdir').rmdir()
after = Path('/data/newdir').exists()
(exists, after)
"""
    result = monty_run(code, mount=md)
    assert result == snapshot((True, False))


def test_unlink(monty_run: RunMonty, test_dir: Path):
    md = MountDir(host_path=str(test_dir), virtual_path='/data', mode='overlay')
    code = """
from pathlib import Path
Path('/data/hello.txt').unlink()
Path('/data/hello.txt').exists()
"""
    result = monty_run(code, mount=md)
    assert result is False
    # Host file should still exist (overlay mode)
    assert (test_dir / 'hello.txt').exists()


def test_rename(monty_run: RunMonty, test_dir: Path):
    md = MountDir(host_path=str(test_dir), virtual_path='/data', mode='overlay')
    code = """
from pathlib import Path
Path('/data/hello.txt').rename('/data/renamed.txt')
(Path('/data/hello.txt').exists(), Path('/data/renamed.txt').read_text())
"""
    result = monty_run(code, mount=md)
    assert result == snapshot((False, 'hello world'))


def test_resolve(monty_run: RunMonty, test_dir: Path):
    md = MountDir(host_path=str(test_dir), virtual_path='/data', mode='read-only')
    result = monty_run("from pathlib import Path; str(Path('/data/subdir/../hello.txt').resolve())", mount=md)
    assert result == snapshot('/data/hello.txt')


# =============================================================================
# Security
# =============================================================================


def test_path_traversal_blocked(monty_run: RunMonty, test_dir: Path):
    md = MountDir(host_path=str(test_dir), virtual_path='/data', mode='read-only')
    with pytest.raises(MontyRuntimeError) as exc_info:
        monty_run("from pathlib import Path; Path('/data/../../etc/passwd').read_text()", mount=md)
    assert 'Permission denied' in str(exc_info.value)


def test_unmounted_path_denied(monty_run: RunMonty, test_dir: Path):
    md = MountDir(host_path=str(test_dir), virtual_path='/data', mode='read-only')
    with pytest.raises(MontyRuntimeError) as exc_info:
        monty_run("from pathlib import Path; Path('/other/file.txt').exists()", mount=md)
    assert 'Permission denied' in str(exc_info.value)


# =============================================================================
# Fallback via os= for non-filesystem ops
# =============================================================================


def test_fallback_for_getenv(monty_run: RunMonty, test_dir: Path):
    def fallback(*, name: str, args: tuple[object, ...], **_: object) -> object:
        if name == 'os.getenv':
            return 'my_value' if args[0] == 'MY_VAR' else None
        return None

    md = MountDir(host_path=str(test_dir), virtual_path='/data', mode='read-only')
    result = monty_run("import os; os.getenv('MY_VAR')", mount=md, os=fallback)
    assert result == snapshot('my_value')


def test_no_fallback_not_implemented(monty_run: RunMonty, test_dir: Path):
    md = MountDir(host_path=str(test_dir), virtual_path='/data', mode='read-only')
    with pytest.raises(MontyRuntimeError) as exc_info:
        monty_run("import os; os.getenv('PATH')", mount=md)
    assert 'is not supported in this environment' in str(exc_info.value)


def test_mounted_calls_do_not_reach_os_callback(monty_run: RunMonty, test_dir: Path):
    """Filesystem calls covered by a mount are serviced by the pool and
    never reach the `os=` callback."""
    calls: list[str] = []

    def fallback(*, name: str, args: tuple[object, ...], **_: object) -> object:
        calls.append(name)
        return None

    md = MountDir(host_path=str(test_dir), virtual_path='/data', mode='read-only')
    result = monty_run("from pathlib import Path; Path('/data/hello.txt').read_text()", mount=md, os=fallback)
    assert result == snapshot('hello world')
    assert calls == []


@pytest.mark.parametrize(
    'code',
    [
        'from helpers import double\ndouble(21)',
        'def compute() -> int:\n    from helpers import double\n    return double(21)\n\ncompute()',
    ],
)
def test_type_check_and_runtime_use_the_same_import_callback(pool: Monty, test_dir: Path, code: str):
    (test_dir / 'subdir' / 'helpers.py').write_text('def double(x: str) -> str:\n    return x * 2\n')
    md = MountDir(host_path=test_dir, virtual_path='/data', mode='read-only')
    reads: list[str] = []

    def os_handler(*, name: str, args: tuple[object, ...], **_: object) -> object:
        if name == 'Path.read_text':
            reads.append(str(args[0]))
            if args[0] == PurePosixPath('/data/subdir/helpers.py'):
                return 'def double(x: int) -> int:\n    return x * 2\n'
        return NOT_HANDLED

    with pool.checkout(type_check=True) as session:
        session.feed_run("import os\nos.chdir('/data/subdir')", mount=md)
        assert session.feed_run(code, mount=md, os=os_handler) == snapshot(42)
    assert reads == snapshot(
        [
            '/data/subdir/helpers/__init__.pyi',
            '/data/subdir/helpers/__init__.py',
            '/data/subdir/helpers.pyi',
            '/data/subdir/helpers.py',
            '/data/subdir/helpers/__init__.py',
            '/data/subdir/helpers.py',
        ]
    )


def test_mounted_stub_only_module_cannot_be_imported_at_runtime(pool: Monty, test_dir: Path):
    (test_dir / 'declarations.pyi').write_text('value: int\n')
    with MountDir(host_path=test_dir, virtual_path='/data', mode='read-only') as mount:
        with pool.checkout(type_check=True) as session:
            with pytest.raises(MontyRuntimeError) as exc_info:
                session.feed_run('from declarations import value\nvalue + 1', mount=mount)
            assert str(exc_info.value) == snapshot("ModuleNotFoundError: No module named 'declarations'")


def test_host_module_without_stubs_still_shadows_a_mounted_module(pool: Monty, test_dir: Path):
    (test_dir / 'helpers.py').write_text('value: int = 42\n')
    (test_dir / 'helpers.pyi').write_text('value: int\n')
    md = MountDir(host_path=test_dir, virtual_path='/data', mode='read-only')
    modules = {'helpers': ExternalModule({'value': 42})}
    with pool.checkout(type_check=True, type_check_format='concise', external_modules=modules) as session:
        with pytest.raises(MontyTypingError) as exc_info:
            session.feed_run('from helpers import value\nvalue', mount=md)
    assert str(exc_info.value) == snapshot(
        'main.py:1:6: error[import-not-found] Cannot resolve imported module `helpers`\n'
    )


# =============================================================================
# Multiple mounts
# =============================================================================


def test_multiple_mounts_different_modes(monty_run: RunMonty, test_dir: Path):
    with tempfile.TemporaryDirectory() as tmpdir2:
        p2 = Path(tmpdir2)
        (p2 / 'file2.txt').write_text('from mount2')

        mounts = [
            MountDir(host_path=str(test_dir), virtual_path='/ro', mode='read-only'),
            MountDir(host_path=str(p2), virtual_path='/rw', mode='read-write'),
        ]
        code = """
from pathlib import Path
a = Path('/ro/hello.txt').read_text()
b = Path('/rw/file2.txt').read_text()
(a, b)
"""
        result = monty_run(code, mount=mounts)
        assert result == snapshot(('hello world', 'from mount2'))


def test_overlapping_mounts_rejected(monty_run: RunMonty, test_dir: Path):
    """Mounts over overlapping host directories are refused: the path spelling
    would pick which mount's mode applies, so the weaker mode would win."""
    mounts = [
        MountDir(host_path=test_dir, virtual_path='/m', mode='read-write'),
        MountDir(host_path=test_dir / 'subdir', virtual_path='/m/subdir', mode='read-only'),
    ]
    with pytest.raises(MontyRuntimeError) as exc_info:
        monty_run('1', mount=mounts)
    assert isinstance(exc_info.value.exception(), ValueError)
    resolved = test_dir.resolve()
    assert str(exc_info.value) == (
        f"ValueError: cannot mount '{resolved / 'subdir'}' at '/m/subdir': it overlaps the mount of "
        f"'{resolved}' at '/m'; mounts must have distinct virtual paths and disjoint host directories"
    )


# =============================================================================
# Session (multi-feed) mount support
# =============================================================================


def test_session_feed_run_with_mount(pool: Monty, test_dir: Path):
    md = MountDir(host_path=str(test_dir), virtual_path='/data', mode='read-only')
    with pool.checkout() as session:
        session.feed_run('from pathlib import Path', mount=md)
        result = session.feed_run("Path('/data/hello.txt').read_text()", mount=md)
    assert result == snapshot('hello world')


def test_overlay_visible_within_feed(pool: Monty, test_dir: Path):
    """Overlay writes, deletes, and mkdirs are all visible within one feed."""
    md = MountDir(host_path=str(test_dir), virtual_path='/data', mode='overlay')
    code = """
from pathlib import Path
Path('/data/new.txt').write_text('version1')
Path('/data/new.txt').write_text('version2')
content = Path('/data/new.txt').read_text()
Path('/data/mydir').mkdir()
Path('/data/mydir/file.txt').write_text('nested')
nested = Path('/data/mydir/file.txt').read_text()
Path('/data/hello.txt').unlink()
deleted = Path('/data/hello.txt').exists()
listing = sorted([p.name for p in Path('/data').iterdir()])
(content, nested, deleted, listing)
"""
    with pool.checkout() as session:
        result = session.feed_run(code, mount=md)
    assert result == snapshot(('version2', 'nested', False, ['data.bin', 'mydir', 'new.txt', 'subdir']))
    # Host filesystem is completely untouched
    assert not (test_dir / 'new.txt').exists()
    assert not (test_dir / 'mydir').exists()
    assert (test_dir / 'hello.txt').read_text() == 'hello world'


def test_overlay_discarded_between_feeds(pool: Monty, test_dir: Path):
    """Overlay writes are discarded when the feed ends — the next feed in the
    same session sees the original host contents again."""
    md = MountDir(host_path=str(test_dir), virtual_path='/data', mode='overlay')
    with pool.checkout() as session:
        session.feed_run('from pathlib import Path', mount=md)
        session.feed_run("Path('/data/new.txt').write_text('from feed1')", mount=md)
        assert session.feed_run("Path('/data/new.txt').exists()", mount=md) is False
        # a host file deleted in overlay mode reappears in the next feed
        session.feed_run("Path('/data/hello.txt').unlink()", mount=md)
        assert session.feed_run("Path('/data/hello.txt').read_text()", mount=md) == snapshot('hello world')
    # Host not modified
    assert not (test_dir / 'new.txt').exists()
    assert (test_dir / 'hello.txt').read_text() == 'hello world'


def test_session_read_write_mount(pool: Monty, test_dir: Path):
    """Read-write mounts write through to the host, so writes persist across feeds."""
    md = MountDir(host_path=str(test_dir), virtual_path='/data', mode='read-write')
    with pool.checkout() as session:
        session.feed_run('from pathlib import Path', mount=md)
        session.feed_run("Path('/data/rw_file.txt').write_text('written')", mount=md)
        result = session.feed_run("Path('/data/rw_file.txt').read_text()", mount=md)
    assert result == snapshot('written')
    # Host was actually modified
    assert (test_dir / 'rw_file.txt').read_text() == 'written'


def test_session_read_only_mount_blocks_write(pool: Monty, test_dir: Path):
    """Read-only mounts in a session reject write operations."""
    md = MountDir(host_path=str(test_dir), virtual_path='/data', mode='read-only')
    with pool.checkout() as session:
        session.feed_run('from pathlib import Path', mount=md)
        with pytest.raises(MontyRuntimeError) as exc_info:
            session.feed_run("Path('/data/nope.txt').write_text('x')", mount=md)
        assert 'Read-only file system' in str(exc_info.value)


# =============================================================================
# os= callback error paths
# =============================================================================


def test_os_callback_marshalling_error(monty_run: RunMonty, test_dir: Path):
    """An os= callback returning an unconvertible value surfaces inside Monty
    as a `TypeError` wrapped in `MontyRuntimeError`, and the MountDir remains
    usable afterwards."""
    md = MountDir(host_path=str(test_dir), virtual_path='/data', mode='read-only')

    def os_cb(*, name: object, args: tuple[object, ...], **_: object) -> object:
        return object()  # unconvertible — surfaces inside Monty as TypeError

    # Path is outside the mount so it falls through to the os= fallback.
    code = "from pathlib import Path; Path('/outside/path.txt').exists()"
    with pytest.raises(MontyRuntimeError) as exc_info:
        monty_run(code, mount=md, os=os_cb)
    assert isinstance(exc_info.value.exception(), TypeError)
    assert_mount_reusable(monty_run, md)


def test_os_callback_lone_surrogate_return_surfaces_inside_monty(monty_run: RunMonty, test_dir: Path):
    """An os= callback returning a lone-surrogate string surfaces inside Monty
    as a catchable `ValueError` rather than escaping as a raw `UnicodeEncodeError`."""
    md = MountDir(host_path=str(test_dir), virtual_path='/data', mode='read-only')

    def os_cb(*, name: object, args: tuple[object, ...], **_: object) -> object:
        return '\ud83d'  # unconvertible UTF-8 — surfaces as ValueError inside Monty

    # Catching inside Monty proves the error arrives as an in-VM exception rather
    # than propagating out as a raw PyErr.
    code = (
        'from pathlib import Path\n'
        'try:\n'
        "    Path('/outside/path.txt').read_text()\n"
        "    result = 'no error'\n"
        'except ValueError as e:\n'
        "    result = 'caught'\n"
        'result'
    )
    assert monty_run(code, mount=md, os=os_cb) == snapshot('caught')


def test_session_survives_os_callback_marshalling_error(pool: Monty, test_dir: Path):
    """A session keeps its state when an os= callback returns an unconvertible
    value — the error surfaces as MontyRuntimeError but the session survives."""
    md = MountDir(host_path=str(test_dir), virtual_path='/data', mode='read-only')

    def os_cb(*, name: object, args: tuple[object, ...], **_: object) -> object:
        return object()  # unconvertible — surfaces inside Monty as TypeError

    with pool.checkout() as session:
        session.feed_run('x = 42')
        code = "from pathlib import Path; Path('/outside/path.txt').exists()"
        with pytest.raises(MontyRuntimeError) as exc_info:
            session.feed_run(code, mount=md, os=os_cb)
        assert isinstance(exc_info.value.exception(), TypeError)
        # Session state must still be intact — `x` is visible in a later snippet.
        assert session.feed_run('x') == snapshot(42)


# =============================================================================
# open() file handles across the boundary
# =============================================================================


def test_open_returns_monty_file_handle(monty_run: RunMonty, test_dir: Path):
    """`open()` returned across the boundary surfaces as `MontyFileHandle`, not a stringified repr."""
    md = MountDir(host_path=str(test_dir), virtual_path='/data', mode='read-only')
    f = monty_run("open('/data/hello.txt')", mount=md)
    assert isinstance(f, MontyFileHandle)
    assert f.path == snapshot('/data/hello.txt')
    assert f.mode == snapshot('r')
    assert f.position == snapshot(0)
    assert (f.binary, f.readable, f.writable) == snapshot((False, True, False))
    assert repr(f) == snapshot("MontyFileHandle(path='/data/hello.txt', mode='r')")


def test_open_binary_write_handle_attrs(monty_run: RunMonty, test_dir: Path):
    """Mode-derived attributes reflect the open() mode string for binary/write opens."""
    md = MountDir(host_path=str(test_dir), virtual_path='/data', mode='read-write')
    f = monty_run("open('/data/out.bin', 'wb')", mount=md)
    assert isinstance(f, MontyFileHandle)
    assert f.mode == snapshot('wb')
    assert (f.binary, f.readable, f.writable) == snapshot((True, False, True))


# =============================================================================
# Symlinks and host-directory requirements
# =============================================================================


def make_symlink(target: Path, link: Path) -> bool:
    """Create a symlink, returning False where the host forbids it.

    Windows needs Developer Mode or elevation, so the symlink tests skip
    rather than fail there.
    """
    try:
        link.symlink_to(target)
    except OSError:
        return False
    return True


def test_relative_symlink_is_followed(monty_run: RunMonty, test_dir: Path):
    """A relative in-mount symlink resolves normally, as in CPython."""
    if not make_symlink(Path('hello.txt'), test_dir / 'rel_link.txt'):
        pytest.skip('host does not permit creating symlinks')
    md = MountDir(host_path=test_dir, virtual_path='/data', mode='read-only')
    code = "from pathlib import Path; Path('/data/rel_link.txt').read_text()"
    assert monty_run(code, mount=md) == snapshot('hello world')


def test_absolute_symlink_target_is_refused(monty_run: RunMonty, test_dir: Path):
    """An absolute symlink target is never followed, even pointing back inside
    the mount: the descriptor has no path of its own, so a leading `/` cannot
    be interpreted. Predicates answer False instead of raising."""
    if not make_symlink(test_dir / 'hello.txt', test_dir / 'abs_link.txt'):
        pytest.skip('host does not permit creating symlinks')
    md = MountDir(host_path=test_dir, virtual_path='/data', mode='read-only')

    with pytest.raises(MontyRuntimeError) as exc_info:
        monty_run("from pathlib import Path; Path('/data/abs_link.txt').read_text()", mount=md)
    assert str(exc_info.value) == snapshot("PermissionError: [Errno 13] Permission denied: '/data/abs_link.txt'")

    predicates = "from pathlib import Path; p = Path('/data/abs_link.txt'); (p.exists(), p.is_file())"
    assert monty_run(predicates, mount=md) == snapshot((False, False))


@pytest.mark.skipif(sys.platform == 'win32', reason='POSIX mode bits')
def test_search_only_directory_mountability(test_dir: Path):
    """Mounting opens a descriptor on the host directory, and whether that
    needs read permission is platform-specific: Linux opens directories with
    `O_PATH` and accepts a search-only one, macOS and the BSDs reject it at
    construction. Root ignores mode bits everywhere."""
    target = test_dir / 'searchonly'
    target.mkdir()
    target.chmod(0o111)
    try:
        if sys.platform.startswith('linux') or os.access(target, os.R_OK):
            assert MountDir(host_path=target, virtual_path='/data').virtual_path == '/data'
            return
        with pytest.raises(TypeError) as exc_info:
            MountDir(host_path=target, virtual_path='/data')
        # The temp path varies per run; everything around it must not.
        message = str(exc_info.value).replace(str(target), '<dir>')
        assert message == snapshot("cannot open host path '<dir>': Permission denied (os error 13)")
    finally:
        target.chmod(0o755)


# =============================================================================
# Working directory
# =============================================================================


def test_cwd_defaults_to_the_first_mount(monty_run: RunMonty, test_dir: Path):
    md = MountDir(host_path=str(test_dir), virtual_path='/data', mode='read-only')
    code = "import os\nfrom pathlib import Path\n(os.getcwd(), Path.cwd(), __file__, open('hello.txt').read())"
    assert monty_run(code, mount=md) == snapshot(('/data', Path('/data'), '/data/main.py', 'hello world'))
    assert monty_run('import os\n(os.getcwd(), __file__)') == snapshot(('/', '/main.py'))


def test_cwd_explicit(monty_run: RunMonty, test_dir: Path):
    md = MountDir(host_path=str(test_dir), virtual_path='/data', mode='read-only')
    code = """
import os
from pathlib import Path
f = open('nested.txt')
(os.getcwd(), f.read(), f.name, [str(p) for p in Path('.').iterdir()])
"""
    assert monty_run(code, mount=md, cwd='/data/subdir/') == (
        '/data/subdir',
        'nested content',
        'nested.txt',
        ['nested.txt'],
    )


@pytest.mark.parametrize(
    'cwd, message',
    [
        pytest.param('data', 'ValueError: cwd must be an absolute POSIX path: "data"', id='relative'),
        pytest.param('', 'ValueError: cwd must be an absolute POSIX path: ""', id='empty'),
        pytest.param('/data\0', 'ValueError: cwd must not contain NUL bytes: "/data\\0"', id='nul'),
    ],
)
def test_cwd_is_validated(monty_run: RunMonty, cwd: str, message: str):
    with pytest.raises(MontyRuntimeError) as exc_info:
        monty_run('1', cwd=cwd)
    assert str(exc_info.value) == message


def test_cwd_persists_across_feeds(pool: Monty, test_dir: Path):
    md = MountDir(host_path=str(test_dir), virtual_path='/data', mode='read-only')
    with pool.checkout() as session:
        # the first feed's mount sets the directory; chdir and the mount-less feed keep it
        code = "import os\nfrom pathlib import Path\nos.chdir(path='subdir')\nstr(Path('.').cwd())"
        assert session.feed_run(code, mount=md) == '/data/subdir'
        assert session.feed_run('os.getcwd()', mount=md) == snapshot('/data/subdir')
        assert session.feed_run('os.getcwd()') == snapshot('/data/subdir')
        # an explicit cwd switches it, and the switch persists too
        assert session.feed_run('os.getcwd()', cwd='/data') == snapshot('/data')
        assert session.feed_run("open('hello.txt').read()", mount=md) == snapshot('hello world')
    with pool.checkout() as session:
        # a session whose first feed has no mount starts at the root and stays there
        assert session.feed_run('import os\nos.getcwd()') == snapshot('/')
        assert session.feed_run('os.getcwd()', mount=md) == snapshot('/')


def test_chdir_errors(monty_run: RunMonty, test_dir: Path):
    md = MountDir(host_path=str(test_dir), virtual_path='/data', mode='read-only')
    with pytest.raises(MontyRuntimeError) as exc_info:
        monty_run("import os\nos.chdir('hello.txt')", mount=md)
    assert str(exc_info.value) == snapshot("NotADirectoryError: [Errno 20] Not a directory: 'hello.txt'")
    with pytest.raises(MontyRuntimeError) as exc_info:
        monty_run("import os\nos.chdir('missing')", mount=md)
    assert str(exc_info.value) == snapshot("FileNotFoundError: [Errno 2] No such file or directory: '/data/missing'")
    # Without a mount or `os` handler, the stat behind chdir has no answerer.
    with pytest.raises(MontyRuntimeError) as exc_info:
        monty_run("import os\nos.chdir('/data')")
    assert str(exc_info.value) == snapshot("PermissionError: Permission denied: '/data'")


@pytest.mark.parametrize('absolute', [False, True])
@pytest.mark.parametrize(
    'prefix, error_type',
    [
        pytest.param('bad\0/../', ValueError, id='nul'),
        pytest.param('a' * 256 + '/../', OSError, id='long-component'),
        pytest.param('a/' * 1000 + '../' * 1000, OSError, id='long-path'),
        pytest.param('a/' * 65 + '../' * 65, OSError, id='deep-path'),
    ],
)
@pytest.mark.parametrize(
    'operation, target',
    [
        ('open(path).read()', 'hello.txt'),
        ('Path(path).read_text()', 'hello.txt'),
        ('os.chdir(path)', '.'),
        ("os.rename(path, 'renamed.txt')", 'hello.txt'),
        ("os.rename('hello.txt', path)", 'renamed.txt'),
    ],
)
def test_paths_are_validated_before_normalization(
    session: MontySession,
    test_dir: Path,
    absolute: bool,
    prefix: str,
    error_type: type[Exception],
    operation: str,
    target: str,
):
    """Cancelled components must still reach the mount's NUL and length checks."""
    md = MountDir(host_path=test_dir, virtual_path='/data', mode='read-write')
    path = ('/data/' if absolute else '') + prefix + target

    def os_handler(**_: object) -> None:
        pytest.fail('invalid paths must be rejected before calling os=')

    with pytest.raises(MontyRuntimeError) as exc_info:
        session.feed_run(
            'import os\nfrom pathlib import Path\n' + operation, inputs={'path': path}, mount=md, os=os_handler
        )
    assert type(exc_info.value.exception()) is error_type
    assert session.feed_run('Path(path).exists()', mount=md) is False
    assert session.feed_run('os.getcwd()') == '/data'
    assert (test_dir / 'hello.txt').read_text() == 'hello world'
    assert not (test_dir / 'renamed.txt').exists()


def test_chdir_normalizes_after_mount_validation(session: MontySession, test_dir: Path):
    """Only successful directory changes update the canonical session cwd."""
    md = MountDir(host_path=test_dir, virtual_path='/data', mode='read-only')
    assert session.feed_run("import os\nos.chdir('./subdir/../subdir//')\nos.getcwd()", mount=md) == '/data/subdir'
    assert session.feed_run("os.chdir('.././')\nos.getcwd()", mount=md) == '/data'
    assert session.feed_run("os.chdir('/data/./subdir/..//')\nos.getcwd()", mount=md) == '/data'


def test_first_feed_failure_keeps_the_mount_default_cwd(pool: Monty, test_dir: Path):
    """A first feed that fails, by parsing or by type checking, still adopts the
    mount default: the worker switches directory as the feed arrives."""
    md = MountDir(host_path=test_dir, virtual_path='/data', mode='read-only')
    with pool.checkout() as session:
        with pytest.raises(MontySyntaxError):
            session.feed_run('def', mount=md)
        assert session.feed_run('import os\nos.getcwd()') == '/data'
    with pool.checkout(type_check=True) as session:
        with pytest.raises(MontyTypingError):
            session.feed_run("x: int = 'a'", mount=md)
        assert session.feed_run('import os\nos.getcwd()') == '/data'


def test_path_length_limits_are_mount_policy(monty_run: RunMonty, test_dir: Path):
    """A feed with no mount passes overlong paths to the callback; a feed with
    any mount rejects them first, even for paths outside every mount."""
    seen: list[object] = []

    def os_handler(*, name: str, args: tuple[object, ...], **_: object) -> object:
        seen.append(args[0])
        return False

    long_path = '/other/' + 'a' * 5000
    assert (
        monty_run('from pathlib import Path\nPath(path).exists()', inputs={'path': long_path}, os=os_handler) is False
    )
    assert seen == [PurePosixPath(long_path)]
    md = MountDir(host_path=test_dir, virtual_path='/data', mode='read-only')
    with pytest.raises(MontyRuntimeError) as exc_info:
        monty_run('import os\nos.stat(path)', inputs={'path': long_path}, mount=md, os=os_handler)
    assert str(exc_info.value) == snapshot(
        "OSError: [Errno 36] File name too long: '/other/aaaaaaaaaaaaa…aaaaaaaaaaaaaaaaaaaa'"
    )
    assert seen == [PurePosixPath(long_path)]


def test_read_text_normalizes_unicode_newlines_with_utf8(monty_run: RunMonty, test_dir: Path):
    raw = 'café\r\nsecond\rthird\u2028fourth\u2029'.encode('utf-8')
    physical_path = test_dir / 'unicode-newlines.txt'
    physical_path.write_bytes(raw)
    expected = snapshot('café\nsecond\nthird\u2028fourth\u2029')
    assert physical_path.read_text(encoding='utf-8') == expected

    mount = MountDir(host_path=test_dir, virtual_path='/data', mode='read-only')
    result = monty_run("from pathlib import Path; Path('/data/unicode-newlines.txt').read_text()", mount=mount)
    assert result == expected


@pytest.mark.parametrize('mode', ['read-only', 'read-write', 'overlay'], ids=['read-only', 'read-write', 'overlay'])
def test_read_text_converts_newlines_for_mount_dir(
    monty_run: RunMonty, test_dir: Path, mode: Literal['read-only', 'read-write', 'overlay']
):
    raw = b'head\r\nbody\rlast\r\r\nend\r'
    (test_dir / 'newlines.txt').write_bytes(raw)
    md = MountDir(host_path=test_dir, virtual_path='/data', mode=mode)
    result = monty_run("from pathlib import Path; Path('/data/newlines.txt').read_text()", mount=md)
    assert result == snapshot('head\nbody\nlast\n\nend\n')
