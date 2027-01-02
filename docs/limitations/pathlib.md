# `pathlib` module

Only one class is exported: `pathlib.Path`. It always represents a virtual
POSIX path inside the sandbox (`/mnt/data/foo.txt`), never a Windows path
even when the host is Windows. `PurePath`, `PurePosixPath`, `PureWindowsPath`,
`PosixPath`, `WindowsPath` are not separately exposed; the printed `repr`
of a `Path` is `PosixPath(...)` for compatibility.

Because the class object and its instances share one type, the class object
answers to the instance name: `pathlib.Path.__name__` and `repr(pathlib.Path)`
give `PosixPath` / `<class 'PosixPath'>`, and `pathlib.Path.nonexistent` raises
`type object 'PosixPath' has no attribute 'nonexistent'`, where CPython names
`Path` (the instance-level spellings, e.g. `Path('/a') / 1`, match CPython).

## Construction

`Path(*segments)` works. Each segment may be a `str` or another `Path`.
Bytes paths are rejected with `TypeError`.

A backslash is read as a separator, so `Path('a\\b')` is `a/b` and `Path('a').with_name('b\\c')` is `b/c`.
On POSIX, CPython keeps the backslash as part of the name.

Two leading slashes are collapsed to one (`Path('//a')` becomes `Path('/a')` with `root == '/'`),
whereas POSIX CPython preserves `//` as a distinct root.
As a result, `Path('//a') == Path('/a')` and ordering compares them as equal.
`Path('//a/b').is_relative_to('/a')` is `True`, and `Path('//a/b').relative_to('/a')` returns `Path('b')`
instead of raising `ValueError`.

`Path.cwd()`, on the class or any instance, returns the sandbox's virtual working directory without a host
round-trip; the host sets it per feed and relative paths are resolved against
it before any I/O method reaches the host (see [os.md](os.md)). `Path.home()`
is **not** implemented: the sandbox has no home directory.

## Pure (no I/O) methods and attributes

Implemented: `name`, `parent`, `stem`, `suffix`, `suffixes`, `parts`,
`anchor`, `drive`, `root`, `is_absolute()`, `is_relative_to(other)`, `relative_to(other, *, walk_up=False)`,
`joinpath(*other)`, `with_name(name)`, `with_stem(stem)`, `with_suffix(suffix)`,
`match(path_pattern, *, case_sensitive=None)`, `as_posix()`, `__fspath__()`.

`with_name`, `with_stem` and `with_suffix` take only a `str`.
Any other argument raises `TypeError: expected string, not <type>`, where CPython's error depends on the method:
`argument of type 'int' is not a container or iterable` from `with_name`, for example, or an `AttributeError` about
`startswith` from `with_suffix`.

`relative_to`, `is_relative_to` and `match` accept `str`, `Path` and `os.DirEntry`,
but do not invoke `__fspath__` on user-defined classes (see [os.md](os.md)).

The `/` operator works in both directions (`Path("a") / "b"`,
`Path("a") / Path("b")`, `"a" / Path("b")`).
Paths also support rich ordering (`<`, `<=`, `>`, `>=`).

Not implemented: `full_match`, `with_segments`.

## I/O methods (yield to host)

These yield an `OsCall` for the host to resolve:

- `exists()`, `is_file()`, `is_dir()`, `is_symlink()`
- `read_text()`, `read_bytes()`
- `write_text(data)`, `write_bytes(data)`, `append_text(data)`, `append_bytes(data)`
- `mkdir(mode=0o777, parents=False, exist_ok=False)`, `unlink(missing_ok=False)`, `rmdir()`
- `iterdir()`, `stat(follow_symlinks=True)`, `rename(target)`, `replace(target)`
- `glob(pattern, *, case_sensitive=None, recurse_symlinks=False)`, `rglob(...)`,
    `walk(top_down=True, on_error=None, follow_symlinks=False)` — see below
- `resolve()`, `absolute()`
- `expanduser()` — expands a leading `~` from `$HOME`; see below
- `open(...)` — see [open.md](open.md) for the supported file API and divergences

`Path.mkdir()` validates `mode` as a C integer, but mounts do not model POSIX permission bits.
`Path.stat()` accepts `follow_symlinks=True`; `False` raises `NotImplementedError`, as with `os.stat()`.
`Path.unlink(missing_ok=True)` suppresses `FileNotFoundError` from mounts and custom callbacks.
Other exceptions propagate.
A relative target remains relative in the returned value; the host receives an absolute path resolved against the cwd.
Both methods use the same host rename operation, so overwrite behavior depends on the backend
(see [os.md](os.md)).

`Path.expanduser()` follows CPython's rule: only a relative path whose first segment starts with `~` is expanded.
A bare `~` segment is resolved through the host's `$HOME` (the same lookup as `os.path.expanduser()`, see
[os.md](os.md)); `~user`, `~~`, an unset `$HOME` and a `$HOME` starting with `~` raise
`RuntimeError: Could not determine home directory.`, where CPython falls back to the password database.
A path that needs no expansion is returned as the same object. A `$HOME` with a leading `//` collapses to `/`
like every Monty path, where CPython keeps `//`.

`Path.expanduser()` counts bound `self` in arity errors, as CPython does
(`Path('a').expanduser(1)` raises `Path.expanduser() takes 1 positional argument but 2 were given`).

`Path.glob()`, `rglob()`, `walk()`, `match()`, `relative_to()`, `is_relative_to()`, `with_name()`, `with_stem()` and
`with_suffix()` count only the visible parameters in arity errors, excluding bound `self`.
Calling an instance method unbound on `Path` requires passing `self` positionally
(`Path.relative_to(p, '/a')`), not as `self=...`.

Not implemented: `touch`, `chmod`, `lchmod`, `owner`,
`group`, `symlink_to`, `hardlink_to`, `link_to`, `readlink`, `lstat`,
`samefile`.

## `glob()`, `rglob()` and `walk()`

Each reads the whole subtree it needs from the host in one call when it is called, then globs or walks that snapshot
inside the sandbox (`os.walk` and `os.scandir` work the same way, see [os.md](os.md)).
Hidden files match `*`.
`**` descends only real directories unless `recurse_symlinks=True`; other wildcards descend symlinked directories.
A trailing `/` selects directories, and an explicit `case_sensitive` matches literal parts by listing.

- **Not lazy.** `glob()` and `rglob()` return a `list_iterator` (CPython: `map`) and `walk()` an iterator typed
    `generator`; both are built from the snapshot, so files created or removed while iterating are not seen.
    Iterating a huge tree still reads all of it up front, charged to the mount's memory limit
    (see [filesystem.md](filesystem.md#directory-scans)).
    Python's default `AbstractOS.path_scan()` raises `RuntimeError` above 100,000 entries (including the root)
    or 100 MB of accumulated path data, estimated at four bytes per character for absolute and relative paths.
    That default ignores the pattern, so for a `**` pattern with a wildcard before its last part (`rglob('*/x')`) it
    descends every symlinked directory, up to 64 levels; links that loop can then exceed the entry cap where CPython,
    whose `**` never follows a link, returns.
- **Pruning `dirnames` in `walk()` works** (`dirnames.remove(...)`, `dirnames.clear()`), but only saves sandbox
    work: the host has already read the pruned directories.
    A name added to `dirnames` is looked up in the snapshot normalized (`./sub`, `sub/../other`), but one that
    leaves the walked directory, absolute or climbing above it with `..`, is reported to `on_error` as missing,
    where CPython lists it.
- **Order is sorted by name within each directory.** CPython yields directory entries in filesystem order.
- **`..` after a wildcard is collapsed lexically**: `'*/../a.txt'` yields `a.txt` once, spelled without the
    `..`, where CPython yields `sub/../a.txt` once per subdirectory and resolves each through the filesystem.
    One that climbs above the directory being globbed matches nothing.
    Leading `..` parts work as in CPython, including their spelling.
- **Duplicates** that CPython yields for overlapping recursive patterns (`'**/*/**'`) may not be repeated.
- **Unreadable subdirectories read as empty**, so `walk(on_error=...)` is only called for the top directory, or for
    a name added to `dirnames` that is not a directory.
- **Errors name the absolute path** for the top directory (`[Errno 2] No such file or directory: '/data/missing'`), as
    every host error does (see [os.md](os.md)); errors for subdirectories use the spelling `walk()` yields.
- **A `bytes` pattern** raises `TypeError: a bytes-like object is required, not 'str'`, as CPython does by accident;
    any other non-path pattern raises CPython's `_path_splitroot_ex` `TypeError`.
- **Without a mount or an `os` handler that answers `Path.scan`**, the host's `PermissionError` is an `OSError`, so
    `glob()` returns nothing and `walk()` reports it to `on_error`, as CPython does for an unreadable directory.
    Python's `AbstractOS` answers `Path.scan` by default; see [the filesystem guide](../filesystem.md).

## Path normalization and the sandbox

I/O calls are handled by mounts or a custom `os` callback. Mounts resolve paths
strictly within mounted roots. See [filesystem.md](filesystem.md).

`iterdir()` preserves the receiver's spelling: `Path('.').iterdir()` returns relative paths such as `Path('file.txt')`,
while `Path('subdir').iterdir()` returns paths beneath `subdir`, matching CPython.
The host receives an absolute request; the interpreter joins each returned entry's name onto the original directory path.
