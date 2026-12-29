---
description: "Which os and os.path functions Monty gives sandboxed Python code, how the host controls files and environment variables, and what is missing."
---

# `os` module

The sandbox exposes a small, host-mediated subset of `os`. Filesystem
functions route through the same OS-call mechanism as `pathlib` and
`open()` (see [pathlib.md](pathlib.md), [open.md](open.md)): the host's mount table (or `os` callback) decides
whether each call is permitted.

## Implemented

- `os.getenv(key, default=None)` — yields to the host; the host decides
    which environment variables are visible (typically a curated subset, not
    the full host environment).
- `os.environ` — property that yields to the host and returns a `dict` of
    the same curated environment. It is a plain dict, not an `os._Environ`
    object: mutating it does **not** propagate back to the host.
- `os.listdir(path=None)` — returns a list of entry names.
- `os.scandir(path=None)` — `DirEntry` objects with `name`, `path`, `is_dir()`, `is_file()`, `is_symlink()`,
    `is_junction()`, `stat()` and `__fspath__()`; the iterator supports `with` and `close()`.
- `os.walk(top, topdown=True, onerror=None, followlinks=False)` — including pruning by mutating `dirnames`.
- `os.stat(path)` — returns the same 10-field stat result as `Path.stat()`.
- `os.mkdir(path, mode=0o777)`, `os.makedirs(name, mode=0o777, exist_ok=False)`
- `os.remove(path)`, `os.unlink(path)`, `os.rmdir(path)`
- `os.rename(src, dst)`, `os.replace(src, dst)`
- `os.urandom(size)` — yields to the host, which must return exactly `size` bytes; any other length, or a
    non-`bytes` value, raises `RuntimeError`.
    Sandboxed code chooses `size`, so a host handler that allocates must cap it.
    Python's `AbstractOS.urandom()` raises `MemoryError` before allocating when `size` exceeds `max_urandom_bytes`,
    1 MiB by default; `OSAccess(max_urandom_bytes=...)` sets it, and zero rejects every nonempty request.
    The `random` module makes this call only under `random_start='call_host'`; by default an unseeded generator
    seeds itself from OS entropy inside the sandbox (see [random.md](random.md)).
- `os.fspath(path)` — pure, no host involvement.
- `os.getcwd()` — pure: the sandbox's virtual working directory.
- `os.getcwdb()` — pure: the same directory as UTF-8 bytes (virtual paths
    are always UTF-8, so no filesystem encoding is involved).
- `os.chdir(path)` — validated through a `Path.stat` host call (see below).
- Constants (fixed POSIX values on every host OS, matching the sandbox's
    POSIX-only path model): `os.sep == '/'`, `os.altsep is None`,
    `os.extsep == '.'`, `os.curdir == '.'`, `os.pardir == '..'`,
    `os.linesep == '\n'`, `os.name == 'posix'`, `os.devnull == '/dev/null'`.

## Divergences from CPython

- **No `bytes` paths.** Paths must be `str` or `pathlib.Path`. `bytes` paths
    raise the path-converter `TypeError` with `bytes` dropped from the
    accepted-types phrase, e.g. `stat: path should be string, os.PathLike or integer, not bytes`,
    and `os.walk`'s `fspath` wording narrows the same way (`expected str or os.PathLike object, not bytes`).
    For every other rejected type the phrase is CPython's verbatim, so `os.stat(1.5)` still
    says `should be string, bytes, os.PathLike or integer`. Note `open()`
    *does* accept `bytes` paths, decoding them as UTF-8; the `os` functions do
    not. The verbatim `os.listdir` phrase is POSIX CPython's, which includes `integer`
    even though Windows CPython omits it (no fd-based listdir there).
- **Every file descriptor is closed.** Where CPython's converter takes an int as
    an fd (`os.stat`, `os.listdir`, `os.chdir`, and the `os.path` functions built on
    `os.stat`), Monty takes it too, but the sandbox has no open fds, so the call fails
    as it would on a closed one: `OSError: [Errno 9] Bad file descriptor: 3` from
    `os.stat(3)` (unnamed from `os.listdir`, whose `fdopendir` route names no file),
    `False` from `os.path.exists(3)`, `isfile` and `isdir`. This holds for the fds
    CPython would find open, including the stdio fds and bools (`os.stat(True)` is
    CPython's `os.stat(1)`, with a `RuntimeWarning`), and for negative ints, which
    CPython reports with a platform errno. Ints outside C `int` raise the converter's
    `OverflowError` (`fd is greater than maximum`) like CPython. `os.stat(fd, follow_symlinks=False)`
    fails on the fd before CPython's `ValueError` about combining the two.
- **No `__fspath__` protocol.** `os.fspath` (and every path-taking function)
    accepts only `str`, `bytes` (fspath only), and `pathlib.Path`: a
    user-defined class implementing `__fspath__` raises `TypeError` instead of
    having its method called.
- **`dir_fd` keywords** (`dir_fd`, `src_dir_fd`, `dst_dir_fd`) are parsed
    for signature parity, but any non-`None` value raises the
    `NotImplementedError` CPython uses on platforms without them
    (`dir_fd unavailable on this platform`). Non-int values raise the
    converter `TypeError` (`argument should be integer or None, not str`).
- **`os.stat(..., follow_symlinks=...)`** raises
    `NotImplementedError: stat: follow_symlinks unavailable on this platform`
    for any *falsy* value. CPython truth-tests the argument, so `False`,
    `None` and `0` all mean "lstat", which Monty has no behavior for.
    `os.lstat` itself is not implemented.
- **All-keyword calls that overflow the signature** are not always reported
    the way CPython reports them. `os.fspath(path='a', foo=1)` and
    `os.listdir(path='.', foo=1)` match (`takes at most 1 keyword argument (2 given)`), but functions with keyword-only
    slots (`os.stat`, `os.mkdir`,
    `os.remove`, `os.rmdir`, `os.rename`) report the first unknown keyword
    (`stat() got an unexpected keyword argument 'foo'`) where CPython reports
    the arity (`stat() takes at most 3 keyword arguments (4 given)`).
- **The working directory is virtual and belongs to the session.** A
    session's first feed sets it (an explicit `cwd`, else that feed's first
    mount's virtual path, else `/`); it then persists across feeds, including
    any `os.chdir()`, until a feed passes `cwd` again. `os.getcwd()` reports
    it and relative paths are resolved against it inside the interpreter, so
    a mount or `os` callback only ever sees absolute paths. Host errors
    therefore name the resolved path
    (`open('missing')` raises `[Errno 2] No such file or directory: '/data/missing'`) where CPython names the argument as written. Absolute
    paths reach mounts as written.
    Joining preserves `.` and `..` so mounts can validate NUL bytes and path limits before normalization.
    Python and JavaScript `os` callbacks receive lexically normalized paths, including both rename arguments.
    The interpreter rejects NUL bytes before dispatch, even in components cancelled by `..`.
    Existence predicates return `False` for these paths; other operations raise `ValueError`.
    Length and depth limits are mount policy: a feed with any mount applies them to every path before the callback
    sees it, including paths no mount covers, while a feed with no mounts passes paths of any length to the callback.
- **`os.chdir(path)` suspends as `Path.stat`** on the resolved target: hosts
    cannot observe a directory change, and without a mount or `os` handler it
    raises `PermissionError`. The interpreter raises `NotADirectoryError`
    when the reply is not a directory, naming the argument as written like
    CPython; `FileNotFoundError` comes from the host and names the resolved
    path. `os.chdir('')` raises `FileNotFoundError` without consulting the
    host. Only after the host accepts the target is the stored directory lexically normalized
    (`..` collapses without consulting symlinks). An integer is a closed fd (`[Errno 9] Bad file descriptor`);
    CPython would `fchdir`. A Rust host that
    answers the stat with a future gets `RuntimeError` instead of a silently
    unchanged directory.
- **`mode` arguments** are type-checked (`'str' object cannot be interpreted as an integer`) but otherwise ignored:
    Monty's filesystem
    backends do not model POSIX permission bits.
- **`os.replace` is an alias of `os.rename`** at the host boundary: both
    suspend with the same rename OS call, so overwrite semantics are whatever
    the host backend does (POSIX rename overwrites; a Windows host may
    refuse). CPython's `os.replace` guarantees overwrite on all platforms.
- **Hosts see pathlib-style call names.** `os.listdir` suspends as
    `Path.iterdir` (the interpreter reduces the returned paths to names),
    `os.stat` and `os.chdir` as `Path.stat`, `os.remove`/`os.unlink` as `Path.unlink`,
    `os.mkdir`/`os.makedirs` as `Path.mkdir`, `os.rename`/`os.replace` and `Path.replace` as `Path.rename`.
    A custom `os` callback cannot distinguish e.g. `os.listdir`
    from `Path.iterdir`.
- **`os.scandir` and `os.walk` read their whole directory or tree when called.** One host call answers each (see
    [pathlib.md](pathlib.md#glob-rglob-and-walk) for the shared divergences: no laziness, sorted entries, unreadable
    subdirectories read as empty). So `os.walk(1.5)` raises its `TypeError` at the call, where CPython's generator
    raises at the first `next()`.
- **`DirEntry` answers from the scan.** `is_dir()`, `is_file()` and `is_symlink()` never ask the host again;
    `stat()` does, and `stat(follow_symlinks=False)` on a symlink raises the same `NotImplementedError` as `os.stat`.
    `inode()` is not implemented and `is_junction()` is always `False`. `DirEntry`, `Path(entry)`, `open(entry)` and
    `os.fspath(entry)` accept it as a path, but other `os.PathLike` objects are still refused (see above).
- **Hosts see one call name for every directory scan.** `os.scandir`, `os.walk`, `Path.walk`, `Path.glob` and
    `Path.rglob` all suspend as `Path.scan`.
- **`os.stat` results** print as `StatResult(...)`, not
    `os.stat_result(...)`, and carry only the 10 core fields, same as
    `Path.stat()` (see [filesystem.md](filesystem.md)).
- **Error side-effects differ slightly for `os.makedirs`**: Monty validates
    `mode` up front, while CPython only fails when it reaches the final
    `mkdir`, after creating parent directories.

## `os.path`

`os.path` is `posixpath` on every host, including Windows, where CPython's is `ntpath`; `import posixpath` yields
the same module.

The host-backed functions (`exists`, `isfile`, `isdir`, `islink`, `lexists`, `ismount`, `samefile`, `getsize`,
`getmtime`, `getatime`, `getctime`, `realpath`) take paths like the `os` functions above: `str` or `pathlib.Path`,
no `bytes`. The `os.stat`-based ones (`exists`, `isfile`, `isdir`, `samefile`, `getsize`, `getmtime`, `getatime`,
`getctime`) treat an int as a closed fd, like CPython; `islink`, `lexists`, `ismount` and `realpath` reject it with
CPython's `TypeError`. The pure functions, `expanduser` and `expandvars` take `bytes` too, as CPython's do.

- `ismount` reports every existing path as a mount point. The sandbox cannot see where the host's mounts begin,
    and `True` is what keeps "walk up until a mount point" loops terminating.
- `samefile` compares `(st_ino, st_dev)` like CPython, but mounts report both as `0` for every file, so for two
    mount paths the normalized virtual paths decide instead and hard links are not detected.
- `samestat` compares the same two fields, so two mount stat results always compare equal.
- `samestat` reads `st_ino` and `st_dev` synchronously, so on a host-backed object a lazy attribute reads as absent
    and raises `AttributeError` (see [classes.md](classes.md)), where CPython would evaluate the getter.
- `realpath` resolves lexically on mounts (see [filesystem.md](filesystem.md)), so a missing path does not raise
    unless `strict` is true, which then raises `FileNotFoundError` naming the resolved path. The
    `NotADirectoryError` and symlink-loop `OSError` of CPython's strict mode never occur, and `ALLOW_MISSING` does
    not exist.
- `expanduser` consults only `$HOME`, through the host: without it the path is returned unchanged, and `~user` is
    always returned unchanged, since the sandbox has no password database to fall back on.
- `expandvars` reads `os.environ` through the host, ignoring entries whose key or value is not `str`. A `bytes`
    path is matched against that same `str` environment encoded as UTF-8, where CPython reads `os.environb`.
- `commonprefix()` does not emit CPython 3.15's deprecation warning.
    For a shared directory prefix, use `commonpath()`.
- `commonprefix` on lists whose elements cannot be ordered reports the lists
    (`'<' not supported between instances of 'list' and 'list'`) where CPython names the elements; this is Monty's
    general list-comparison wording.
- `sameopenfile` is not implemented: there are no file descriptors to `fstat`.
- `supports_unicode_filenames` is always `False` (CPython sets it on macOS only).

## Not implemented

Everything else, including but not limited to: `os.fchdir`, `os.fwalk`,
`os.removedirs`, `os.renames`, `os.lstat`, `os.access`, `os.symlink`,
`os.readlink`, `os.link`, `os.chmod`, `os.chown`, `os.umask`, `os.truncate`,
`os.utime`, `os.system`, `os.popen`, `os.fork`, `os.exec*`, `os.spawn*`,
`os.kill`, `os.pipe`, `os.read`, `os.write`, `os.open`, `os.close`,
`os.dup`, `os.fsync`, `os.cpu_count`, `os.getpid`,
`os.getuid`, `os.getgid`, `os.uname`, `os.terminal_size`, `os.get_terminal_size`.

`subprocess`, `signal`, `socket`, `threading`, `multiprocessing` are not
importable either (see [modules.md](modules.md)).
