# /// monty
# xfail = ['cpython']
# ///
# Tests for Monty-specific sys module values

import sys

for stream in (sys.stdout, sys.stderr):
    try:
        stream.flush()
    except AttributeError as exc:
        assert str(exc) == "'_io.TextIOWrapper' object has no attribute 'flush'"
    else:
        assert False, 'expected flush to raise AttributeError'
    try:
        stream.write('x')
    except AttributeError as exc:
        assert str(exc) == "'_io.TextIOWrapper' object has no attribute 'write'"
    else:
        assert False, 'expected write to raise AttributeError'

# === sys.version ===
assert sys.version == '3.15.3 (Monty)', f'version should be 3.15.3 (Monty), got {sys.version!r}'

# === sys.version_info exact values ===
assert sys.version_info[0] == 3
assert sys.version_info[1] == 15
assert sys.version_info[2] == 3
assert sys.version_info[3] == 'final'
assert sys.version_info[4] == 0

# === sys.version_info named attributes ===
assert sys.version_info.major == 3
assert sys.version_info.minor == 15
assert sys.version_info.micro == 3
assert sys.version_info.releaselevel == 'final'
assert sys.version_info.serial == 0

# === sys.version_info tuple equality ===
# This works because NamedTuple equality compares only by elements, not type_name
assert sys.version_info == (3, 15, 3, 'final', 0)

# === sys.platform ===
assert sys.platform == 'monty', f'platform should be monty, got {sys.platform!r}'

# === sys.hexversion ===
assert sys.hexversion == 0x030F03F0

# === sys.copyright ===
assert sys.copyright == 'Copyright (c) Pydantic Services Inc. 2026 to present'

# === The sandbox has no install tree ===
assert sys.executable == ''
assert sys.prefix == ''
assert sys.exec_prefix == ''
assert sys.base_prefix == ''
assert sys.base_exec_prefix == ''
# prefix == base_prefix, so the usual "am I in a virtualenv?" test says no
assert sys.prefix == sys.base_prefix
assert sys.platlibdir == 'lib'
assert sys.abiflags == ''

# === Monty never writes bytecode ===
assert sys.dont_write_bytecode is True
assert sys.pycache_prefix is None

# === sys.builtin_module_names lists native modules ===
# `gc` is only registered in test builds, so compare against the production set.
assert tuple(name for name in sys.builtin_module_names if name != 'gc') == (
    '_io',
    '_operator',
    'annotationlib',
    'asyncio',
    'base64',
    'binascii',
    'bisect',
    'builtins',
    'collections',
    'copy',
    'csv',
    'dataclasses',
    'datetime',
    'decimal',
    'errno',
    'fnmatch',
    'functools',
    'hashlib',
    'itertools',
    'json',
    'math',
    'os',
    'os.path',
    'pathlib',
    'posixpath',
    'pydantic',
    'random',
    're',
    'statistics',
    'sys',
    'time',
    'tomllib',
    'typing',
    'unicodedata',
)

# === sys.flags: Monty is started with no switches ===
# The two fields that describe the sandbox rather than an unset switch
assert sys.flags.dont_write_bytecode == 1
assert sys.flags.hash_randomization == 0
assert sys.flags == (0, 0, 0, 0, 1, 0, 0, 0, 0, 0, 0, 0, 0, False, 1, 0, False, 4300)

# === sys.argv holds the script name and nothing else ===
assert sys.argv == ['import__sys_monty.py']
# argv[0] is what __file__ places under the working directory
assert __file__ == '/import__sys_monty.py'
# The list is mutable, but a fresh module per import means edits do not survive one
sys.argv.append('--flag')
assert sys.argv == ['import__sys_monty.py', '--flag']
import sys as reimported_sys

assert reimported_sys.argv == ['import__sys_monty.py']

# CPython 3.14 carries three more flags outside the sequence; they describe the
# GIL and thread-context machinery Monty has no equivalent of
for missing_flag in ('gil', 'thread_inherit_context', 'context_aware_warnings'):
    try:
        getattr(sys.flags, missing_flag)
        assert False, f'expected sys.flags.{missing_flag} to raise AttributeError'
    except AttributeError as exc:
        assert str(exc) == f"'sys.flags' object has no attribute '{missing_flag}'"

# === Attributes describing CPython internals stay absent ===
for missing in ('hash_info', 'int_info', 'thread_info', 'ps1', 'ps2'):
    try:
        getattr(sys, missing)
        assert False, f'expected sys.{missing} to raise AttributeError'
    except AttributeError as exc:
        assert str(exc) == f"module 'sys' has no attribute '{missing}'"
