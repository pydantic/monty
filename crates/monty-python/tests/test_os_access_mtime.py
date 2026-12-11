import datetime
import pickle
from copy import deepcopy
from pathlib import PurePosixPath
from types import SimpleNamespace

import pytest

from pydantic_monty import CallbackFile, MemoryFile, Monty, OSAccess, os_access


@pytest.fixture
def clock(monkeypatch: pytest.MonkeyPatch) -> SimpleNamespace:
    clock = SimpleNamespace(now=100.0)
    monkeypatch.setattr(os_access, 'time', SimpleNamespace(time=lambda: clock.now))
    return clock


def test_direct_stat_preserves_mtime(clock: SimpleNamespace) -> None:
    fs = OSAccess([MemoryFile('/dir/file', 'content')])
    for now in (100.0, 200.0):
        clock.now = now
        assert fs.path_stat(PurePosixPath('/dir/file')).st_mtime == 100.0
        assert fs.path_stat(PurePosixPath('/dir')).st_mtime == 100.0


def test_copied_filesystem_preserves_mtime(clock: SimpleNamespace) -> None:
    file = PurePosixPath('/dir/file')
    fs = OSAccess([MemoryFile(file, 'content')])
    clock.now = 200.0
    for copied in (deepcopy(fs), pickle.loads(pickle.dumps(fs))):
        assert copied.path_stat(file).st_mtime == 100.0
        copied.path_unlink(file)
        assert copied.path_stat(file.parent).st_mtime == 200.0
    assert fs.path_stat(file.parent).st_mtime == 100.0


def test_worker_stat_preserves_mtime(clock: SimpleNamespace, pool: Monty) -> None:
    fs = OSAccess([MemoryFile('/dir/file', 'content')])
    fixed = datetime.datetime(2000, 1, 1, tzinfo=datetime.UTC)
    with pool.checkout(os_policy={'datetime': fixed}) as session:
        session.feed_run("from pathlib import Path\nf = Path('/dir/file')", os=fs)
        code = '(f.stat().st_mtime, f.parent.stat().st_mtime)'
        assert session.feed_run(code, os=fs) == (100.0, 100.0)
        clock.now = 200.0
        assert session.feed_run(code, os=fs) == (100.0, 100.0)
        session.feed_run("f.write_text('replacement')", os=fs)
        assert session.feed_run(code, os=fs) == (200.0, 100.0)
        assert session.feed_run('import time\ntime.time()', os=fs) == fixed.timestamp()


def test_file_mutations(clock: SimpleNamespace) -> None:
    file = PurePosixPath('/file')
    fs = OSAccess(max_total_file_bytes=4)
    clock.now = 200.0
    fs.path_write_text(file, 'a')
    assert fs.path_stat(file).st_mtime == fs.path_stat(file.parent).st_mtime == 200.0

    clock.now = 300.0
    fs.path_open(file, 'a')
    fs.path_append_text(file, '')
    assert fs.path_read_text(file) == 'a'
    assert fs.path_stat(file).st_mtime == 200.0
    fs.path_append_bytes(file, b'b')
    assert fs.path_stat(file).st_mtime == 300.0

    clock.now = 400.0
    fs.path_write_bytes_at(file, 0, b'A')
    assert fs.path_stat(file).st_mtime == 400.0
    clock.now = 500.0
    with pytest.raises(OSError, match='No space left on device'):
        fs.path_append_text(file, 'too large')
    assert fs.path_stat(file).st_mtime == 400.0
    fs.path_open(file, 'w')
    assert fs.path_stat(file).st_mtime == 500.0
    assert fs.path_stat(file.parent).st_mtime == 200.0


def test_directory_mutations(clock: SimpleNamespace) -> None:
    left = PurePosixPath('/left')
    right = PurePosixPath('/right')
    subdir = left / 'subdir'
    file = subdir / 'file'
    fs = OSAccess([MemoryFile(file, 'a'), MemoryFile(right / 'old', 'b')])
    clock.now = 200.0
    fs.path_mkdir(right / 'a' / 'b', parents=True, exist_ok=False)
    assert fs.path_stat(right).st_mtime == fs.path_stat(right / 'a' / 'b').st_mtime == 200.0
    assert fs.path_stat(right.parent).st_mtime == 100.0

    clock.now = 300.0
    with pytest.raises(FileNotFoundError):
        fs.path_rename(file, right / 'missing' / 'file')
    fs.path_rename(file, file)
    fs.path_mkdir(right, parents=False, exist_ok=True)
    assert fs.path_stat(file).st_mtime == fs.path_stat(subdir).st_mtime == 100.0
    assert fs.path_stat(right).st_mtime == 200.0
    fs.path_rename(subdir, right / 'subdir')
    assert fs.path_stat(left).st_mtime == fs.path_stat(right).st_mtime == 300.0
    assert fs.path_stat(right / 'subdir').st_mtime == fs.path_stat(right / 'subdir' / 'file').st_mtime == 100.0

    clock.now = 400.0
    fs.path_rename(right / 'subdir' / 'file', right / 'old')
    assert fs.path_stat(right / 'old').st_mtime == 100.0
    assert fs.path_stat(right / 'subdir').st_mtime == fs.path_stat(right).st_mtime == 400.0
    clock.now = 500.0
    fs.path_rmdir(right / 'subdir')
    assert fs.path_stat(right).st_mtime == 500.0
    clock.now = 600.0
    fs.path_unlink(right / 'old')
    assert fs.path_stat(right).st_mtime == 600.0


def test_callback_file_mtime(clock: SimpleNamespace) -> None:
    content = 'a'

    def write(path: PurePosixPath, data: str | bytes) -> None:
        nonlocal content
        if data == 'fail':
            raise PermissionError(path)
        assert isinstance(data, str)
        content = data

    file = PurePosixPath('/file')
    fs = OSAccess([CallbackFile(file, read=lambda _: content, write=write)])
    clock.now = 200.0
    with pytest.raises(PermissionError):
        fs.path_write_text(file, 'fail')
    assert fs.path_stat(file).st_mtime == 100.0
    fs.path_append_text(file, 'b')
    assert fs.path_stat(file).st_mtime == 200.0
    content = 'external'
    clock.now = 300.0
    result = fs.path_stat(file)
    assert result.st_size == len(content)
    assert result.st_mtime == 200.0
