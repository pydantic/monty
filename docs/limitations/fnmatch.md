# `fnmatch` module

`fnmatch()`, `filter()` and `filterfalse()` are case-sensitive and never normalise separators.
Monty's `os.path` is `posixpath` on every host, whereas CPython on Windows folds case and turns `/` into `\`.
A non-string name in `filter()` or `filterfalse()` reaches the matcher, as it does on POSIX CPython;
Windows CPython passes it through `os.fspath()` first.

Matching uses Monty's [`re` engine](re.md#engine-level-differences), so its compilation and backtracking limits also apply to globs.
