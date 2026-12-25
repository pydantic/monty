# `sys` module

The module exposes only the attributes listed below; every other `sys.*`
access raises `AttributeError`.

## Attributes

- `sys.version` — the string `"3.15.3 (Monty)"`.
- `sys.version_info` — named tuple `(major=3, minor=15, micro=3, releaselevel='final', serial=0)`.
- `sys.hexversion` — `0x030F03F0`, the packed form of that `version_info`.
- `sys.api_version` — `1013`, CPython 3.15's C API version. Monty has no C API,
    so nothing can be loaded against it; the number is reported only so
    version-gated code reads what it expects.
- `sys.argv` — a one-element list holding the script name, with any host
    directory component stripped (`['main.py']`), so `sys.argv[0]` is what
    `__file__` places under the working directory. Monty runs no command line,
    so there is never an argument after `argv[0]`; passing arguments from the
    host is not supported.
- `sys.platform` — the string `"monty"`, not `"linux"` / `"darwin"` /
    `"win32"`. Code that branches on the host OS will not work; the sandbox
    does not expose which OS it runs on.
- `sys.copyright` — Monty's copyright line, not CPython's.
- `sys.builtin_module_names` lists the names of Monty's native modules, including aliases such as `posixpath`.
    The tuple includes `json`, `re` and `typing`, which are not built-in modules in CPython.
    Vendored Python modules and modules provided by the host are absent.
- `sys.modules` returns a fresh dict of the current sandbox's cached native, vendored and file modules.
    It excludes host-provided module values and the entry script (`__main__`).
    Mutating the dict does not change the cache, and later imports do not update an earlier copy.
- `sys.lazy_modules` returns a fresh set of pending explicit import targets; mutating it does not change import behavior.
    A declaration can remain listed after its binding is overwritten or deleted.
    Relative targets without a known package are not listed.
- `sys.maxsize` — `2**63 - 1` on every target, including 32-bit wasm where the
    real container ceiling is lower. Resource limits bind long before either.
- `sys.maxunicode` — `1114111` (`U+10FFFF`), as in CPython.
- `sys.byteorder` — always `"little"`; Monty builds for no big-endian target.
- `sys.float_info` — the IEEE 754 binary64 properties of the `f64` Monty stores
    floats in, so the values match CPython. `rounds` is `1` (round-to-nearest)
    and nothing in the sandbox can change it.
- `sys.float_repr_style` — always `"short"`.
- `sys.hash_info` — the 9 fields CPython 3.14 reports for 64-bit platforms:
    `width=64`, `modulus=2**61 - 1`, `inf=314159`, `nan=0`, `imag=1000003`,
    `algorithm='siphash13'`, `hash_bits=64`, `seed_bits=128`, `cutoff=0`.
    These constants are exposed for stdlib code that reads `sys.hash_info`.
    Note that Monty's string, float, and container hashing uses its own algorithm
    and does not reproduce CPython's SipHash-1-3 hashes (see [builtins.md](builtins.md)).
- `sys.executable`, `sys.prefix`, `sys.exec_prefix`, `sys.base_prefix`,
    `sys.base_exec_prefix` — the empty string. The sandbox has no install tree,
    and CPython documents the empty string for a path it cannot determine.
    `prefix == base_prefix`, so the usual virtualenv test reports "not in one".
- `sys.platlibdir` — `"lib"`, joined onto a `sys.prefix` that is empty.
- `sys.abiflags` — the empty string; Monty has no ABI. CPython does not define
    this attribute at all on Windows.
- `sys.dont_write_bytecode` — `True`, where CPython defaults to `False`. Monty
    never writes bytecode to disk.
- `sys.pycache_prefix` — always `None`.
- `sys.flags` — the same 18 fields CPython 3.15 reports, in the same order.
    `utf8_mode` and `dont_write_bytecode` are always `1`; Monty has no other encoding and never writes bytecode.
    `hash_randomization` is `0` because Monty seeds no hashes; CPython reports `1` by default.
    `int_max_str_digits` is `4300`, the limit Monty enforces, but there is no `sys.set_int_max_str_digits` to change it.
    The remaining switches read `0` / `False`, including `safe_path` even though the sandbox has no `sys.path`.
    CPython 3.15 carries three
    further fields *outside* the sequence — `gil`, `thread_inherit_context` and
    `context_aware_warnings`, reachable by name but not by index and not
    counted by `len()`. They describe the GIL and thread-context machinery
    Monty does not have, so they raise `AttributeError`; the 18-element
    sequence itself matches CPython's.
- `sys.stdin` / `sys.__stdin__` are both `None` because the sandbox has no standard input.
- `sys.stdout` / `sys.stderr` — opaque marker objects with no methods. They
    cannot be written to via `.write()`, and `sys.stdout.flush()` and the rest
    raise `AttributeError`. They are useful only as `print(..., file=...)`,
    which routes output to that stream through the host print callback (see
    [print.md](print.md)).

## Not implemented

`path`, `exit`, `exc_info`, `getrecursionlimit`,
`getsizeof`, `getrefcount`, `intern`, `displayhook`, `excepthook`,
`settrace`, `setprofile`, `__stdout__`, `_getframe`, `audit`.

`int_info` and `thread_info` also raise `AttributeError`.

`ps1` and `ps2` are absent, so `hasattr(sys, 'ps1')` correctly reports that the
sandbox is not an interactive prompt.

The private install-layout attributes `_base_executable`, `_framework`, `_git`,
`_home` and `_stdlib_dir` are absent for the same reason as `sys.prefix` and
friends: there is no install tree.

Production builds do not expose `sys.setrecursionlimit`. Test builds expose a
lowering-only hook so shared fixtures can force deterministic recursion errors;
it cannot raise the host-configured ceiling. See
[recursion limits](../resource-limits.md#recursion).
