---
description: "How Python's fnmatch module works in Monty: matching is always case-sensitive, path separators are left alone and regex engine limits apply."
---

# `fnmatch` module

`fnmatch()`, `filter()` and `filterfalse()` are case-sensitive and never normalise separators.
Monty's `os.path` is `posixpath` on every host, whereas CPython on Windows folds case and turns `/` into `\`.
A non-string name in `filter()` or `filterfalse()` reaches the matcher, as it does on POSIX CPython;
Windows CPython passes it through `os.fspath()` first.

Matching uses Monty's [`re` engine](re.md), so its compilation and backtracking limits also apply to globs.
A match already running in the regex engine cannot be interrupted by a [duration check](../resource-limits.md#time).
